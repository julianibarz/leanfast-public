//! An in-process sampling profiler, for machines where `perf` and `ptrace` are not available.
//!
//! Off unless the server starts with `LEANFAST_PROF=HZ[,RECORDS[,cpu|wall]]`: otherwise nothing below
//! runs, no handler is installed and no thread is started. RECORDS (default 131072, 256 bytes each) is the
//! size of each of the two rings. When on:
//!
//! - Every thread of the process gets its own POSIX timer on its own CPU-time clock
//!   (`timer_create` on the thread's clock, `SIGEV_THREAD_ID`), which sends that thread SIGPROF after
//!   each 1/HZ s of CPU time it used. A thread is sampled in proportion to its own CPU use, whatever
//!   the other threads do. `setitimer(ITIMER_PROF)` and `CLOCK_PROCESS_CPUTIME_ID` have one timer for
//!   the whole process: the kernel checks it on a tick and sends the signal to the process, so at most
//!   one sample per expiry check is taken however many cores are busy, and lost expiries are not
//!   counted. Here a tick that found several periods elapsed is reported as the signal's overrun, and
//!   the sample carries it as its weight.
//! - The profiler thread (`lf-prof`) lists `/proc/self/task` every 50 ms, makes a timer for each new
//!   thread (Lean's pool workers and check threads included) and deletes those of threads that ended.
//!   A thread that lives less than 50 ms may be missed.
//! - The SIGPROF handler takes no lock and calls nothing but `clock_gettime`, `gettid` and
//!   `process_vm_readv`. It claims one record of the active ring with one atomic add (a full ring
//!   counts a drop) and stores: thread id, monotonic time, weight, the interrupted pc and sp, and up to
//!   `MAX_CAND` words from the first `SCAN_BYTES` above sp that point into an executable mapping
//!   (return-address candidates; neither libleanshared nor Lean's generated code nor Rust's release
//!   code keeps frame pointers, so there is no chain to walk). The stack is read with
//!   `process_vm_readv` on this process, which returns short instead of faulting; where that call is
//!   refused, only the rest of sp's own page is read. All signals are blocked while it runs, so neither
//!   the engine's SIGUSR2 nor an asynchronous cancellation leaves it half done.
//! - `dump` switches to the other ring, waits for the handlers still writing to the old one, writes
//!   its records with a copy of `/proc/self/maps` and the threads seen, and empties it.
//!
//! With `wall` the timers run on the monotonic clock instead: every thread is sampled at HZ whether it
//! runs or waits, and a waiting thread's sample is the system call it waits in, with its callers (use a
//! low HZ: each sample wakes the thread; the C library, Rust and libuv retry a wait that a signal interrupted).
//!
//! A thread that blocks SIGPROF is not sampled while it does (a given-up check thread that is parked
//! blocks everything); `dump` lists them.

use lf_core::json::Json;
use std::path::Path;

/// Words per record: header, time, pc, sp, then candidates.
pub const REC_WORDS: usize = 32;
const HEAD_WORDS: usize = 4;
const MAX_CAND: usize = REC_WORDS - HEAD_WORDS;
const SCAN_BYTES: usize = 4096;
const DEFAULT_RECORDS: usize = 131_072;
const MAGIC: u64 = u64::from_le_bytes(*b"LFPROF01");

/// Starts the profiler if `LEANFAST_PROF` asks for it. Returns the line to log, if any.
pub fn start_from_env() -> Option<String> {
    let v = std::env::var("LEANFAST_PROF").ok()?;
    let v = v.trim();
    if v.is_empty() || v == "0" {
        return None;
    }
    let mut it = v.split(',');
    let hz = it.next().and_then(|s| s.trim().parse::<u64>().ok()).filter(|&h| (1..=100_000).contains(&h));
    let records = match it.next().map(str::trim) {
        None | Some("") => Some(DEFAULT_RECORDS),
        Some(s) => s.parse::<usize>().ok().filter(|&n| n >= 1024),
    };
    let wall = match it.next().map(str::trim) {
        None | Some("cpu") => Some(false),
        Some("wall") => Some(true),
        Some(_) => None,
    };
    match (hz, records, wall, it.next()) {
        (Some(hz), Some(records), Some(wall), None) => Some(imp::start(hz, records, wall)),
        _ => Some(format!(
            "leanfastd: profiler: LEANFAST_PROF={v:?} is not HZ[,RECORDS[,cpu|wall]] (HZ 1..100000, RECORDS >= 1024); off"
        )),
    }
}

/// Writes the samples taken since the last dump (or the start) to `dir` and starts a new window.
pub fn dump(dir: &Path) -> Result<Json, String> {
    imp::dump(dir)
}

/// Writes the stack of every thread of this process to `dir` (`stacks.json`, with `maps.txt` for
/// offline symbols: `linux/lfprof.py DIR`), whether the profiler runs or not. Each thread is sent
/// SIGPROF once (`tgkill`); the profiler's handler, seeing a signal sent by this process with
/// `tgkill` while a dump is waiting for it, copies the thread's registers and the top `SNAP_BYTES`
/// of its stack instead of taking a sample. A thread that does not run the handler within
/// `SNAP_WAIT` (it blocks the signal: a given-up check thread, a handler's own mask) is read from
/// outside: `/proc/self/task/TID/syscall` names the stack pointer and pc of a thread waiting in a
/// system call, and the stack is copied with `process_vm_readv`. `why` goes into the file.
pub fn stacks(dir: &Path, why: &str) -> Result<Json, String> {
    imp::stacks(Some(dir), why).map(|(summary, _)| summary)
}

/// What `stacks` writes to `stacks.json`, without writing it: every thread with its pc.
pub fn threads_now(why: &str) -> Result<Json, String> {
    imp::stacks(None, why).map(|(_, meta)| meta)
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod imp {
    use lf_core::json::Json;
    use std::path::Path;

    pub fn start(_: u64, _: usize, _: bool) -> String {
        "leanfastd: profiler: only built for Linux on x86_64 and aarch64; off".into()
    }

    pub fn dump(_: &Path) -> Result<Json, String> {
        Err("the profiler is only built for Linux on x86_64 and aarch64".into())
    }

    pub fn stacks(_: Option<&Path>, _: &str) -> Result<(Json, Json), String> {
        Err("stack dumps are only built for Linux on x86_64 and aarch64".into())
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod imp {
    use super::*;
    use std::cell::UnsafeCell;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
    use std::time::Duration;

    struct Ring {
        base: AtomicPtr<u64>,
        next: AtomicUsize,
        writers: AtomicUsize,
        dropped: AtomicU64,
    }

    static RINGS: [Ring; 2] = [const {
        Ring { base: AtomicPtr::new(std::ptr::null_mut()), next: AtomicUsize::new(0), writers: AtomicUsize::new(0), dropped: AtomicU64::new(0) }
    }; 2];
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static CAP: AtomicUsize = AtomicUsize::new(0);
    static ON: AtomicBool = AtomicBool::new(false);
    static HZ: AtomicU64 = AtomicU64::new(0);
    static PID: AtomicI32 = AtomicI32::new(0);
    static READV: AtomicBool = AtomicBool::new(false);
    static DUMPING: AtomicBool = AtomicBool::new(false);
    static WINDOW_START: AtomicU64 = AtomicU64::new(0);
    static TIMERS: AtomicUsize = AtomicUsize::new(0);
    static TIMER_ERRORS: AtomicU64 = AtomicU64::new(0);
    static NO_SCRATCH: AtomicU64 = AtomicU64::new(0);
    static WALL: AtomicBool = AtomicBool::new(false);
    // Counts and flags of process_vm_readv are unsigned long: a plain literal through the variadic
    // `syscall` would leave the upper half of the register undefined.
    const N0: libc::c_ulong = 0;
    const N1: libc::c_ulong = 1;
    const N2: libc::c_ulong = 2;

    // Executable mappings, sorted, in two buffers: the profiler thread fills the one not in use and
    // then switches. A handler that reads a buffer while it is rewritten only misjudges candidates.
    const MAX_RANGES: usize = 2048;
    struct Ranges {
        n: AtomicUsize,
        r: [[AtomicU64; 2]; MAX_RANGES],
    }
    static RANGES: [Ranges; 2] = [const { Ranges { n: AtomicUsize::new(0), r: [const { [AtomicU64::new(0), AtomicU64::new(0)] }; MAX_RANGES] } }; 2];
    static RANGES_CUR: AtomicUsize = AtomicUsize::new(0);

    // Stack copies for handlers running at the same time; one is taken with a compare-and-swap.
    const SCRATCH: usize = 64;
    struct Scratch(UnsafeCell<[u64; SCAN_BYTES / 8]>);
    // SAFETY: a buffer is used only by the handler that set its `BUSY` flag.
    unsafe impl Sync for Scratch {}
    static BUF: [Scratch; SCRATCH] = [const { Scratch(UnsafeCell::new([0; SCAN_BYTES / 8])) }; SCRATCH];
    static BUSY: [AtomicBool; SCRATCH] = [const { AtomicBool::new(false) }; SCRATCH];

    // Every thread seen, for the dump (written by the profiler thread only).
    const MAX_THREADS: usize = 8192;
    static SEEN_TID: [AtomicU32; MAX_THREADS] = [const { AtomicU32::new(0) }; MAX_THREADS];
    static SEEN_NAME: [[AtomicU64; 2]; MAX_THREADS] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; MAX_THREADS];
    static SEEN_N: AtomicUsize = AtomicUsize::new(0);
    // CPU time and voluntary switches at the last dump (written by the dump, one at a time).
    static SEEN_LAST: [[AtomicU64; 2]; MAX_THREADS] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; MAX_THREADS];

    fn now_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime is async-signal-safe and writes only `ts`.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn regs(ctx: *mut libc::c_void) -> (u64, u64) {
        let uc = &*(ctx as *const libc::ucontext_t);
        (uc.uc_mcontext.gregs[libc::REG_RIP as usize] as u64, uc.uc_mcontext.gregs[libc::REG_RSP as usize] as u64)
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn regs(ctx: *mut libc::c_void) -> (u64, u64) {
        let uc = &*(ctx as *const libc::ucontext_t);
        (uc.uc_mcontext.pc, uc.uc_mcontext.sp)
    }

    fn in_exec(r: &Ranges, n: usize, w: u64) -> bool {
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if w < r.r[mid][0].load(Relaxed) {
                hi = mid;
            } else if w >= r.r[mid][1].load(Relaxed) {
                lo = mid + 1;
            } else {
                return true;
            }
        }
        false
    }

    /// Copies up to `SCAN_BYTES` from `sp` into `buf` without faulting; returns the bytes copied.
    unsafe fn read_stack(sp: u64, buf: *mut u64) -> usize {
        let page = 4096u64;
        let first = (((sp / page) + 1) * page - sp).min(SCAN_BYTES as u64) as usize;
        if READV.load(Relaxed) {
            let local = libc::iovec { iov_base: buf as *mut libc::c_void, iov_len: SCAN_BYTES };
            // Split at the page boundary so that an unmapped second page still leaves the first.
            let remote = [
                libc::iovec { iov_base: sp as *mut libc::c_void, iov_len: first },
                libc::iovec { iov_base: (sp + first as u64) as *mut libc::c_void, iov_len: SCAN_BYTES - first },
            ];
            let n = libc::syscall(libc::SYS_process_vm_readv, PID.load(Relaxed), &local, N1, remote.as_ptr(), N2, N0);
            return if n > 0 { n as usize } else { 0 };
        }
        // sp's own page is mapped: it holds the word sp points at.
        let words = first / 8;
        for i in 0..words {
            *buf.add(i) = std::ptr::read_volatile((sp as *const u64).add(i));
        }
        words * 8
    }

    extern "C" fn on_prof(_: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // SAFETY: all of it is async-signal-safe: atomics, plain stores into memory this module owns,
        // clock_gettime, and two system calls; errno is put back.
        unsafe {
            let errno = *libc::__errno_location();
            sample(info, ctx);
            *libc::__errno_location() = errno;
        }
    }

    unsafe fn sample(info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // si_pid of a signal sent with kill or tgkill: offset 16 on 64-bit Linux.
        if (*info).si_code == libc::SI_TKILL && *((info as *const u8).add(16) as *const i32) == PID.load(Relaxed) && snap_take(ctx) {
            return;
        }
        let (pc, sp) = regs(ctx);
        let tid = libc::syscall(libc::SYS_gettid) as u64;
        // si_overrun of a POSIX timer: periods that elapsed without a signal of their own.
        let overrun = if (*info).si_code == libc::SI_TIMER { *((info as *const u8).add(20) as *const i32) } else { 0 };
        let weight = (1 + overrun.max(0) as u64).min(0xffff);
        let ring = loop {
            let r = ACTIVE.load(SeqCst);
            RINGS[r].writers.fetch_add(1, SeqCst);
            if ACTIVE.load(SeqCst) == r {
                break &RINGS[r];
            }
            RINGS[r].writers.fetch_sub(1, SeqCst);
        };
        let i = ring.next.fetch_add(1, Relaxed);
        if i >= CAP.load(Relaxed) {
            ring.dropped.fetch_add(weight, Relaxed);
            ring.writers.fetch_sub(1, SeqCst);
            return;
        }
        let rec = ring.base.load(Relaxed).add(i * REC_WORDS);
        let mut n = 0;
        let mut flags = 0u64;
        if let Some(s) = (0..SCRATCH).find(|&s| BUSY[s].compare_exchange(false, true, Acquire, Relaxed).is_ok()) {
            let buf = BUF[s].0.get() as *mut u64;
            let got = read_stack(sp, buf) / 8;
            flags |= if READV.load(Relaxed) { 1 } else { 2 };
            let cur = &RANGES[RANGES_CUR.load(Acquire)];
            let rn = cur.n.load(Acquire);
            for k in 0..got {
                let w = *buf.add(k);
                if in_exec(cur, rn, w) {
                    std::ptr::write_volatile(rec.add(HEAD_WORDS + n), w);
                    n += 1;
                    if n == MAX_CAND {
                        break;
                    }
                }
            }
            BUSY[s].store(false, Release);
        } else {
            NO_SCRATCH.fetch_add(1, Relaxed);
        }
        std::ptr::write_volatile(rec.add(1), now_ns());
        std::ptr::write_volatile(rec.add(2), pc);
        std::ptr::write_volatile(rec.add(3), sp);
        let head = (tid & 0xffff_ffff) | (n as u64) << 32 | flags << 40 | weight << 48;
        (*(rec as *const AtomicU64)).store(head, Release);
        ring.writers.fetch_sub(1, SeqCst);
    }

    fn alloc_ring(records: usize) -> *mut u64 {
        let layout = std::alloc::Layout::from_size_align(records * REC_WORDS * 8, 4096).unwrap();
        // SAFETY: non-zero size. Zeroed memory from the system comes as untouched pages.
        unsafe { std::alloc::alloc_zeroed(layout) as *mut u64 }
    }

    pub fn start(hz: u64, records: usize, wall: bool) -> String {
        if ON.swap(true, SeqCst) {
            return "leanfastd: profiler: already running".into();
        }
        let (a, b) = (alloc_ring(records), alloc_ring(records));
        if a.is_null() || b.is_null() {
            return "leanfastd: profiler: cannot allocate its rings; off".into();
        }
        RINGS[0].base.store(a, SeqCst);
        RINGS[1].base.store(b, SeqCst);
        CAP.store(records, SeqCst);
        HZ.store(hz, SeqCst);
        WALL.store(wall, SeqCst);
        // SAFETY: getpid has no preconditions.
        PID.store(unsafe { libc::getpid() }, SeqCst);
        READV.store(readv_works(), SeqCst);
        refresh_ranges();
        WINDOW_START.store(now_ns(), SeqCst);
        // SAFETY: installs a handler that is async-signal-safe (see `on_prof`). The mask blocks every
        // signal, the C library's own (cancellation, set*id) among them, which `sigfillset` leaves out.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_prof as *const () as usize;
            // SA_ONSTACK: on a stack that is almost used up the signal frame would land in the guard,
            // and that SIGSEGV, blocked by this mask, would kill the process. Check threads and Lean's
            // workers have an alternate stack (embed/src/engine.rs `enter_fault_stack`).
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
            libc::sigfillset(&mut sa.sa_mask);
            *(&mut sa.sa_mask as *mut libc::sigset_t as *mut u64) = !0;
            libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
        }
        let started = std::thread::Builder::new().name("lf-prof".into()).spawn(move || watch(hz));
        if let Err(e) = started {
            return format!("leanfastd: profiler: cannot start its thread: {e}; off");
        }
        format!(
            "leanfastd: profiler: {hz} Hz of each thread's {} time, 2 rings of {records} records ({} MiB each), \
             stack scan {SCAN_BYTES} B ({})",
            if wall { "wall-clock" } else { "CPU" },
            (records * REC_WORDS * 8) >> 20,
            if READV.load(SeqCst) { "process_vm_readv" } else { "process_vm_readv refused: sp's page only" }
        )
    }

    fn readv_works() -> bool {
        let src = [0x5a5a_u64; 4];
        let mut dst = [0u64; 4];
        let local = libc::iovec { iov_base: dst.as_mut_ptr() as *mut libc::c_void, iov_len: 32 };
        let remote = libc::iovec { iov_base: src.as_ptr() as *mut libc::c_void, iov_len: 32 };
        // SAFETY: both buffers are 32 bytes and live.
        let n = unsafe { libc::syscall(libc::SYS_process_vm_readv, libc::getpid(), &local, N1, &remote, N1, N0) };
        n == 32 && dst == src
    }

    fn refresh_ranges() {
        let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return };
        let mut v: Vec<(u64, u64)> = maps
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let (range, perms) = (f.next()?, f.next()?);
                if perms.as_bytes().get(2) != Some(&b'x') {
                    return None;
                }
                let (a, b) = range.split_once('-')?;
                Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
            })
            .collect();
        v.sort_unstable();
        v.truncate(MAX_RANGES);
        let next = 1 - RANGES_CUR.load(SeqCst);
        let t = &RANGES[next];
        t.n.store(0, SeqCst);
        for (i, (a, b)) in v.iter().enumerate() {
            t.r[i][0].store(*a, Relaxed);
            t.r[i][1].store(*b, Relaxed);
        }
        t.n.store(v.len(), Release);
        RANGES_CUR.store(next, Release);
    }

    fn comm(tid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/self/task/{tid}/comm")).ok().map(|s| s.trim_end().to_string())
    }

    fn name_words(name: &str) -> [u64; 2] {
        let mut b = [0u8; 16];
        let n = name.len().min(16);
        b[..n].copy_from_slice(&name.as_bytes()[..n]);
        [u64::from_le_bytes(b[..8].try_into().unwrap()), u64::from_le_bytes(b[8..].try_into().unwrap())]
    }

    fn set_name(slot: usize, name: &str) {
        let w = name_words(name);
        SEEN_NAME[slot][0].store(w[0], Relaxed);
        SEEN_NAME[slot][1].store(w[1], Relaxed);
    }

    fn make_timer(tid: u32, period_ns: u64) -> Option<libc::c_int> {
        // The kernel's CPU clock of one thread: MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED). In wall-clock
        // mode a waiting thread is woken too; the sample shows where it waits.
        let clock: libc::clockid_t =
            if WALL.load(Relaxed) { libc::CLOCK_MONOTONIC } else { (!(tid as libc::clockid_t) << 3) | 6 };
        // SAFETY: plain system calls on values that live through them.
        unsafe {
            let mut sev: libc::sigevent = std::mem::zeroed();
            sev.sigev_notify = libc::SIGEV_THREAD_ID;
            sev.sigev_signo = libc::SIGPROF;
            sev.sigev_notify_thread_id = tid as libc::c_int;
            let mut id: libc::c_int = 0;
            if libc::syscall(libc::SYS_timer_create, clock, &mut sev, &mut id) != 0 {
                return None;
            }
            let p = libc::timespec { tv_sec: (period_ns / 1_000_000_000) as _, tv_nsec: (period_ns % 1_000_000_000) as _ };
            let its = libc::itimerspec { it_interval: p, it_value: p };
            if libc::syscall(libc::SYS_timer_settime, id, 0, &its, std::ptr::null_mut::<libc::itimerspec>()) != 0 {
                libc::syscall(libc::SYS_timer_delete, id);
                return None;
            }
            Some(id)
        }
    }

    fn tasks() -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return Vec::new() };
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect()
    }

    fn watch(hz: u64) {
        let period = (1_000_000_000 / hz).max(1);
        let mut timers: HashMap<u32, (libc::c_int, usize)> = HashMap::new();
        let mut round = 0u64;
        loop {
            let live = tasks();
            for &tid in &live {
                if timers.contains_key(&tid) {
                    continue;
                }
                let slot = SEEN_N.load(Relaxed);
                if slot < MAX_THREADS {
                    SEEN_TID[slot].store(tid, Relaxed);
                    set_name(slot, &comm(tid).unwrap_or_default());
                    SEEN_N.store(slot + 1, Release);
                }
                match make_timer(tid, period) {
                    Some(id) => {
                        timers.insert(tid, (id, slot));
                    }
                    None => {
                        TIMER_ERRORS.fetch_add(1, Relaxed);
                        timers.insert(tid, (-1, slot));
                    }
                }
            }
            timers.retain(|tid, (id, _)| {
                let keep = live.contains(tid);
                if !keep && *id >= 0 {
                    // SAFETY: a timer this thread made and has not deleted.
                    unsafe { libc::syscall(libc::SYS_timer_delete, *id) };
                }
                keep
            });
            TIMERS.store(timers.values().filter(|(id, _)| *id >= 0).count(), Relaxed);
            round += 1;
            // Names change after a thread starts; mappings change with every library loaded.
            if round.is_multiple_of(20) {
                refresh_ranges();
                for (tid, (_, slot)) in &timers {
                    if *slot < MAX_THREADS {
                        if let Some(name) = comm(*tid) {
                            set_name(*slot, &name);
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn proc_field(tid: u32, file: &str) -> Option<String> {
        std::fs::read_to_string(format!("/proc/self/task/{tid}/{file}")).ok()
    }

    /// SIGPROF is signal 27 on x86_64 and aarch64: bit 26 of SigBlk.
    fn blocks_prof(status: &str) -> Option<bool> {
        let l = status.lines().find(|l| l.starts_with("SigBlk:"))?;
        let mask = u64::from_str_radix(l["SigBlk:".len()..].trim(), 16).ok()?;
        Some(mask & 1 << (libc::SIGPROF - 1) != 0)
    }

    fn threads_json() -> Json {
        let live = tasks();
        let n = SEEN_N.load(Acquire);
        let mut out = Vec::new();
        for slot in 0..n {
            let tid = SEEN_TID[slot].load(Relaxed);
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&SEEN_NAME[slot][0].load(Relaxed).to_le_bytes());
            b[8..].copy_from_slice(&SEEN_NAME[slot][1].load(Relaxed).to_le_bytes());
            let name = String::from_utf8_lossy(&b).trim_end_matches('\0').to_string();
            let mut t = Json::obj().with("tid", tid as u64).with("name", name).with("live", live.contains(&tid));
            if live.contains(&tid) {
                // First field of schedstat: nanoseconds on a CPU since the thread started.
                let cpu = proc_field(tid, "schedstat").and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok());
                let status = proc_field(tid, "status").unwrap_or_default();
                let field = |name: &str| {
                    status.lines().find_map(|l| l.strip_prefix(name)).and_then(|v| v.trim().parse::<u64>().ok())
                };
                let vcs = field("voluntary_ctxt_switches:");
                let window = |i: usize, now: Option<u64>| {
                    now.map(|v| v.saturating_sub(SEEN_LAST[slot][i].swap(v, Relaxed)))
                };
                t = t
                    .with("cpu_ns", cpu)
                    .with("cpu_ns_window", window(0, cpu))
                    .with("voluntary_switches", vcs)
                    .with("voluntary_switches_window", window(1, vcs))
                    .with("involuntary_switches", field("nonvoluntary_ctxt_switches:"))
                    .with("blocks_sigprof", blocks_prof(&status));
            }
            out.push(t);
        }
        Json::from(out)
    }

    pub fn dump(dir: &Path) -> Result<Json, String> {
        if !ON.load(SeqCst) {
            return Err("the profiler is off (start the server with LEANFAST_PROF=HZ)".into());
        }
        if DUMPING.swap(true, SeqCst) {
            return Err("another dump is being written".into());
        }
        let r = dump_locked(dir);
        DUMPING.store(false, SeqCst);
        r
    }

    fn dump_locked(dir: &Path) -> Result<Json, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let old = ACTIVE.load(SeqCst);
        ACTIVE.store(1 - old, SeqCst);
        let end = now_ns();
        let start = WINDOW_START.swap(end, SeqCst);
        let ring = &RINGS[old];
        // A handler runs for microseconds with every signal blocked; 200 ms means one was lost.
        let mut stuck = false;
        let t0 = std::time::Instant::now();
        while ring.writers.load(SeqCst) != 0 {
            if t0.elapsed() > Duration::from_millis(200) {
                stuck = true;
                ring.writers.store(0, SeqCst);
                break;
            }
            std::thread::yield_now();
        }
        let cap = CAP.load(SeqCst);
        let n = ring.next.load(SeqCst).min(cap);
        let dropped = ring.dropped.swap(0, SeqCst);
        let base = ring.base.load(SeqCst);
        // SAFETY: no handler writes this ring now; `n` records of it were claimed.
        let words = unsafe { std::slice::from_raw_parts(base, n * REC_WORDS) };
        let complete = (0..n).filter(|i| words[i * REC_WORDS] != 0).count();
        let hz = HZ.load(SeqCst);
        let write = || -> std::io::Result<()> {
            let mut f = std::io::BufWriter::new(std::fs::File::create(dir.join("samples.bin"))?);
            for w in [MAGIC, REC_WORDS as u64, n as u64, hz, dropped, start, end, PID.load(SeqCst) as u64] {
                f.write_all(&w.to_le_bytes())?;
            }
            for w in words {
                f.write_all(&w.to_le_bytes())?;
            }
            f.flush()?;
            std::fs::write(dir.join("maps.txt"), std::fs::read("/proc/self/maps")?)?;
            Ok(())
        };
        let written = write();
        // Clearing the headers is enough: a handler writes the body before it sets the header.
        for i in 0..n {
            // SAFETY: as above.
            unsafe { (*(base.add(i * REC_WORDS) as *const AtomicU64)).store(0, SeqCst) };
        }
        ring.next.store(0, SeqCst);
        written.map_err(|e| format!("{}: {e}", dir.display()))?;
        let meta = Json::obj()
            .with("dir", dir.display().to_string())
            .with("hz", hz)
            .with("clock", if WALL.load(SeqCst) { "wall" } else { "cpu" })
            .with("samples", complete)
            .with("incomplete", n - complete)
            .with("dropped", dropped)
            .with("capacity", cap)
            .with("window_s", (end - start) as f64 / 1e9)
            .with("timers", TIMERS.load(SeqCst))
            .with("timer_errors", TIMER_ERRORS.load(SeqCst))
            .with("no_scratch", NO_SCRATCH.load(SeqCst))
            .with("handler_lost", stuck)
            .with("stack_read", if READV.load(SeqCst) { "process_vm_readv" } else { "page of sp" })
            .with("threads", threads_json());
        std::fs::write(dir.join("meta.json"), format!("{meta}\n")).map_err(|e| format!("{}: {e}", dir.display()))?;
        let summary = Json::obj()
            .with("dir", dir.display().to_string())
            .with("samples", complete)
            .with("dropped", dropped)
            .with("window_s", (end - start) as f64 / 1e9)
            .with("timers", TIMERS.load(SeqCst));
        Ok(summary)
    }

    // Stack snapshots (`stacks`). One dump at a time owns the table; a handler that finds its thread
    // in it copies the registers and stack and marks the entry done. `SNAP_WRITERS` counts handlers
    // inside, so that the dump frees the table only once none is.
    const SNAP_BYTES: usize = 32 * 1024;
    const SNAP_WORDS: usize = SNAP_BYTES / 8;
    const SNAP_WAIT: Duration = Duration::from_millis(300);
    const SNAP_FREE: u32 = 0;
    const SNAP_TAKING: u32 = 1;
    const SNAP_DONE: u32 = 2;

    struct Snap {
        tid: AtomicU32,
        state: AtomicU32,
        pc: AtomicU64,
        sp: AtomicU64,
        bytes: AtomicUsize,
    }

    static SNAP_TABLE: AtomicPtr<Snap> = AtomicPtr::new(std::ptr::null_mut());
    static SNAP_BUF: AtomicPtr<u64> = AtomicPtr::new(std::ptr::null_mut());
    static SNAP_N: AtomicUsize = AtomicUsize::new(0);
    static SNAP_WRITERS: AtomicUsize = AtomicUsize::new(0);
    static SNAPPING: AtomicBool = AtomicBool::new(false);
    static HANDLER: AtomicBool = AtomicBool::new(false);

    /// In the handler: whether this signal was a snapshot's (taken or already taken).
    unsafe fn snap_take(ctx: *mut libc::c_void) -> bool {
        SNAP_WRITERS.fetch_add(1, SeqCst);
        let n = SNAP_N.load(SeqCst);
        let table = SNAP_TABLE.load(SeqCst);
        let buf = SNAP_BUF.load(SeqCst);
        if n == 0 || table.is_null() || buf.is_null() {
            SNAP_WRITERS.fetch_sub(1, SeqCst);
            return false;
        }
        let tid = libc::syscall(libc::SYS_gettid) as u32;
        let mut ours = false;
        for i in 0..n {
            let e = &*table.add(i);
            if e.tid.load(Relaxed) != tid {
                continue;
            }
            ours = true;
            if e.state.compare_exchange(SNAP_FREE, SNAP_TAKING, SeqCst, Relaxed).is_ok() {
                let (pc, sp) = regs(ctx);
                let got = read_span(sp, buf.add(i * SNAP_WORDS), SNAP_BYTES, true);
                e.pc.store(pc, Relaxed);
                e.sp.store(sp, Relaxed);
                e.bytes.store(got, Relaxed);
                e.state.store(SNAP_DONE, Release);
            }
            break;
        }
        SNAP_WRITERS.fetch_sub(1, SeqCst);
        ours
    }

    /// Copies up to `len` bytes from `sp` into `buf` without faulting, page by page so that an
    /// unmapped page ends the copy there; returns the bytes copied. `own`: `sp` is the calling
    /// thread's own stack pointer, whose page is mapped, so it can be read directly when
    /// process_vm_readv is refused.
    unsafe fn read_span(sp: u64, buf: *mut u64, len: usize, own: bool) -> usize {
        const PAGES: usize = SNAP_BYTES / 4096 + 1;
        let page = 4096u64;
        let mut remote = [libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }; PAGES];
        let (mut at, mut left, mut k) = (sp, len as u64, 0);
        while left > 0 && k < PAGES {
            let n = ((at / page + 1) * page - at).min(left);
            remote[k] = libc::iovec { iov_base: at as *mut libc::c_void, iov_len: n as usize };
            at += n;
            left -= n;
            k += 1;
        }
        let local = libc::iovec { iov_base: buf as *mut libc::c_void, iov_len: len };
        let n = libc::syscall(libc::SYS_process_vm_readv, PID.load(Relaxed), &local, N1, remote.as_ptr(), k as libc::c_ulong, N0);
        if n > 0 {
            return n as usize;
        }
        if !own {
            return 0;
        }
        // process_vm_readv refused (a seccomp filter): the page of sp is mapped.
        let words = remote[0].iov_len.min(len) / 8;
        for i in 0..words {
            *buf.add(i) = std::ptr::read_volatile((sp as *const u64).add(i));
        }
        words * 8
    }

    /// The profiler's handler on SIGPROF, if the profiler did not install it: a SIGPROF with no
    /// handler would end the process.
    fn ensure_handler() -> Result<(), String> {
        if ON.load(SeqCst) || HANDLER.load(SeqCst) {
            return Ok(());
        }
        // SAFETY: reads the present action; installs the async-signal-safe `on_prof`.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGPROF, std::ptr::null(), &mut old);
            let mine = on_prof as *const () as usize;
            if old.sa_sigaction != libc::SIG_DFL && old.sa_sigaction != libc::SIG_IGN && old.sa_sigaction != mine {
                return Err("SIGPROF has a handler that is not the profiler's".into());
            }
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = mine;
            // SA_ONSTACK: a thread whose stack is nearly used up takes the signal on its alternate
            // stack, where it has one.
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
            libc::sigfillset(&mut sa.sa_mask);
            *(&mut sa.sa_mask as *mut libc::sigset_t as *mut u64) = !0;
            if libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut()) != 0 {
                return Err(format!("sigaction: {}", std::io::Error::last_os_error()));
            }
        }
        HANDLER.store(true, SeqCst);
        Ok(())
    }

    /// Executable mappings of this process, sorted, with the file of each.
    fn exec_maps(maps: &str) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = maps
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let (range, perms) = (f.next()?, f.next()?);
                if perms.as_bytes().get(2) != Some(&b'x') {
                    return None;
                }
                let (a, b) = range.split_once('-')?;
                Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
            })
            .collect();
        v.sort_unstable();
        v
    }

    fn hex(w: u64) -> String {
        format!("{w:#x}")
    }

    /// `/proc/self/task/TID/syscall`: the call's number, and the stack pointer and pc of a thread
    /// waiting in one ("running" otherwise).
    fn syscall_regs(text: &str) -> Option<(i64, u64, u64)> {
        let f: Vec<&str> = text.split_whitespace().collect();
        if f.len() < 9 {
            return None;
        }
        let num = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        Some((f[0].parse().ok()?, num(f[7])?, num(f[8])?))
    }

    pub fn stacks(dir: Option<&Path>, why: &str) -> Result<(Json, Json), String> {
        if SNAPPING.swap(true, SeqCst) {
            return Err("another stack dump is being written".into());
        }
        let r = stacks_locked(dir, why);
        SNAPPING.store(false, SeqCst);
        r
    }

    fn stacks_locked(dir: Option<&Path>, why: &str) -> Result<(Json, Json), String> {
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        PID.store(pid, SeqCst);
        if !ON.load(SeqCst) {
            READV.store(readv_works(), SeqCst);
        }
        ensure_handler()?;
        let self_tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        let tids = tasks();
        let n = tids.len();
        let table: Vec<Snap> = tids
            .iter()
            .map(|&t| Snap { tid: AtomicU32::new(t), state: AtomicU32::new(SNAP_FREE), pc: AtomicU64::new(0), sp: AtomicU64::new(0), bytes: AtomicUsize::new(0) })
            .collect();
        let mut buf = vec![0u64; n * SNAP_WORDS];
        let t0 = std::time::Instant::now();
        SNAP_BUF.store(buf.as_mut_ptr(), SeqCst);
        SNAP_TABLE.store(table.as_ptr() as *mut Snap, SeqCst);
        SNAP_N.store(n, SeqCst);
        let mut sent = vec![false; n];
        for (i, &tid) in tids.iter().enumerate() {
            // A thread that blocks the signal would run the handler only later, and the kernel's
            // io_uring threads ("iou-*") never: both are read from outside at once.
            let blocked = proc_field(tid, "status").is_none_or(|st| blocks_prof(&st) != Some(false));
            if blocked || comm(tid).is_some_and(|c| c.starts_with("iou-")) {
                continue;
            }
            // SAFETY: a signal to a thread of this process whose handler is `on_prof`.
            sent[i] = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid as libc::c_int, libc::SIGPROF) } == 0;
        }
        while t0.elapsed() < SNAP_WAIT {
            if (0..n).all(|i| !sent[i] || table[i].state.load(Acquire) == SNAP_DONE) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let waited = t0.elapsed();
        // No handler may start on the table from here, and none may still be inside.
        SNAP_N.store(0, SeqCst);
        while SNAP_WRITERS.load(SeqCst) != 0 {
            std::thread::yield_now();
        }
        SNAP_TABLE.store(std::ptr::null_mut(), SeqCst);
        SNAP_BUF.store(std::ptr::null_mut(), SeqCst);

        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let exec = exec_maps(&maps);
        let is_code = |w: u64| {
            let i = exec.partition_point(|r| r.0 <= w);
            i > 0 && w < exec[i - 1].1
        };
        let (mut by_signal, mut by_syscall, mut silent) = (0u64, 0u64, 0u64);
        let mut out = Vec::new();
        let mut outside = vec![0u64; SNAP_WORDS];
        for (i, &tid) in tids.iter().enumerate() {
            let status = proc_field(tid, "status").unwrap_or_default();
            let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_string());
            let count = |name: &str| field(name).and_then(|v| v.parse::<u64>().ok());
            let syscall = proc_field(tid, "syscall").map(|s| s.trim().to_string());
            let cpu = proc_field(tid, "schedstat").and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok());
            let check = lf_core::threadmem::check_of(tid);
            let (source, pc, sp, words): (&str, u64, u64, &[u64]) = if table[i].state.load(Acquire) == SNAP_DONE {
                by_signal += 1;
                let got = table[i].bytes.load(Relaxed) / 8;
                ("signal", table[i].pc.load(Relaxed), table[i].sp.load(Relaxed), &buf[i * SNAP_WORDS..i * SNAP_WORDS + got])
            } else if let Some((_, sp, pc)) = syscall.as_deref().and_then(syscall_regs) {
                by_syscall += 1;
                // SAFETY: `outside` holds SNAP_WORDS words.
                let got = unsafe { read_span(sp, outside.as_mut_ptr(), SNAP_BYTES, false) } / 8;
                (if got > 0 { "syscall" } else { "registers" }, pc, sp, &outside[..got])
            } else {
                silent += 1;
                ("none", 0, 0, &[])
            };
            let frames: Vec<Json> = words.iter().filter(|&&w| is_code(w)).map(|&w| Json::from(hex(w))).collect();
            let t = Json::obj()
                .with("tid", tid as u64)
                .with("name", comm(tid).unwrap_or_default())
                .with("check", check)
                .with("this_thread", tid == self_tid)
                .with("state", field("State:"))
                .with("cpu_ns", cpu)
                .with("voluntary_switches", count("voluntary_ctxt_switches:"))
                .with("involuntary_switches", count("nonvoluntary_ctxt_switches:"))
                .with("blocks_sigprof", blocks_prof(&status))
                .with("syscall", syscall)
                .with("signalled", sent[i])
                .with("source", source)
                .with("pc", (pc != 0).then(|| hex(pc)))
                .with("sp", (sp != 0).then(|| hex(sp)))
                .with("stack_bytes", words.len() * 8)
                .with("frames", Json::from(frames));
            out.push(t);
        }
        drop(table);
        drop(buf);
        let summary = Json::obj()
            .with("dir", dir.map(|d| d.display().to_string()))
            .with("threads", n)
            .with("by_signal", by_signal)
            .with("by_syscall", by_syscall)
            .with("without_stack", silent)
            .with("waited_ms", waited.as_millis() as u64);
        let meta = Json::obj()
            .with("pid", pid as u64)
            .with("time", lf_core::platform::rfc3339(lf_core::platform::now_ms()))
            .with("why", why)
            .with("profiler", ON.load(SeqCst))
            .with("stack_read", if READV.load(SeqCst) { "process_vm_readv" } else { "page of sp" })
            .with("scan_bytes", SNAP_BYTES)
            .with("summary", summary.clone())
            .with("threads", Json::from(out));
        let write = |dir: &Path| -> std::io::Result<()> {
            std::fs::write(dir.join("maps.txt"), maps.as_bytes())?;
            std::fs::write(dir.join("stacks.json"), format!("{meta}\n"))
        };
        if let Some(dir) = dir {
            write(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok((summary, meta))
    }
}

#[cfg(all(test, target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn records(dir: &Path) -> Vec<(u64, u64, u64)> {
        let raw = std::fs::read(dir.join("samples.bin")).unwrap();
        let w: Vec<u64> = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!((w[0], w[1] as usize), (MAGIC, REC_WORDS));
        let n = w[2] as usize;
        assert_eq!(w.len(), 8 + n * REC_WORDS);
        (0..n).map(|i| &w[8 + i * REC_WORDS..]).filter(|r| r[0] != 0).map(|r| (r[0] & 0xffff_ffff, r[0] >> 48, r[2])).collect()
    }

    #[test]
    fn a_stack_dump_has_every_thread_also_one_that_blocks_the_signal() {
        let dir = std::env::temp_dir().join(format!("lfstacks-test-{}", std::process::id()));
        let waiter = |block: bool| {
            let (back, ready) = std::sync::mpsc::channel::<u64>();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let h = std::thread::Builder::new()
                .name(if block { "blocks".into() } else { "waits".into() })
                .spawn(move || {
                    if block {
                        // SAFETY: changes this thread's own mask.
                        unsafe {
                            let mut m: libc::sigset_t = std::mem::zeroed();
                            libc::sigemptyset(&mut m);
                            libc::sigaddset(&mut m, libc::SIGPROF);
                            libc::pthread_sigmask(libc::SIG_BLOCK, &m, std::ptr::null_mut());
                        }
                    }
                    // SAFETY: gettid has no preconditions.
                    back.send(unsafe { libc::syscall(libc::SYS_gettid) } as u64).unwrap();
                    wait.recv().unwrap();
                })
                .unwrap();
            (ready.recv().unwrap(), go, h)
        };
        let (a, go_a, ha) = waiter(false);
        let (b, go_b, hb) = waiter(true);
        std::thread::sleep(Duration::from_millis(50));
        let summary = stacks(&dir, "test").unwrap();
        let meta = Json::parse(&std::fs::read_to_string(dir.join("stacks.json")).unwrap()).unwrap();
        let threads = meta.get("threads").and_then(Json::as_arr).unwrap();
        let find = |tid: u64| threads.iter().find(|t| t.get("tid").and_then(Json::as_u64) == Some(tid)).unwrap();
        let source = |tid: u64| find(tid).get("source").and_then(Json::as_str).unwrap().to_string();
        let frames = |tid: u64| find(tid).get("frames").and_then(Json::as_arr).map_or(0, |f| f.len());
        assert_eq!(source(a), "signal");
        assert_eq!(find(a).get("name").and_then(Json::as_str), Some("waits"));
        assert!(frames(a) > 0, "frames of a waiting thread");
        assert_eq!((source(b), find(b).get("blocks_sigprof").and_then(Json::as_bool)), ("syscall".to_string(), Some(true)));
        assert!(frames(b) > 0, "frames of a thread read from outside");
        assert!(find(a).get("this_thread").and_then(Json::as_bool) == Some(false));
        assert_eq!(summary.get("threads").and_then(Json::as_u64), Some(threads.len() as u64));
        assert!(std::fs::read_to_string(dir.join("maps.txt")).unwrap().contains("r-xp"));
        // the blocked signal arrives once the thread unblocks it, after the dump: nothing breaks
        go_a.send(()).unwrap();
        go_b.send(()).unwrap();
        ha.join().unwrap();
        hb.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn busy_threads_are_sampled_by_their_own_cpu_time_and_a_dump_starts_a_new_window() {
        let dir = std::env::temp_dir().join(format!("lfprof-test-{}", std::process::id()));
        assert!(imp::start(1000, 4096, false).contains("1000 Hz"), "started");
        let spin = |ms: u64| {
            std::thread::Builder::new()
                .name("spin".into())
                .spawn(move || {
                    // SAFETY: gettid has no preconditions.
                    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u64;
                    let cpu_ms = || {
                        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                        // SAFETY: writes only `ts`.
                        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
                        ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
                    };
                    let mut x = 0u64;
                    while cpu_ms() < ms {
                        x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                    }
                    tid
                })
                .unwrap()
        };
        let (a, b) = (spin(1000), spin(1000));
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        let first = dump(&dir.join("1")).unwrap();
        let recs = records(&dir.join("1"));
        assert_eq!(first.get("samples").and_then(Json::as_u64), Some(recs.len() as u64));
        // 1 s of CPU each, less what they used before the profiler thread found them (it lists
        // threads every 50 ms, later on a loaded machine): a weight of up to 1000 at 1000 Hz. The
        // upper bound is the property (own CPU time, not wall time); the lower one only shows that
        // samples are not lost wholesale.
        for tid in [a, b] {
            let w: u64 = recs.iter().filter(|r| r.0 == tid).map(|r| r.1).sum();
            assert!((500..=1010).contains(&w), "thread {tid}: weight {w}");
        }
        assert!(recs.iter().all(|r| r.2 != 0), "every sample has a pc");
        let meta = lf_core::json::Json::parse(&std::fs::read_to_string(dir.join("1/meta.json")).unwrap()).unwrap();
        let threads = meta.get("threads").and_then(Json::as_arr).unwrap();
        assert!(threads.iter().any(|t| t.get("tid").and_then(Json::as_u64) == Some(a)
            && t.get("name").and_then(Json::as_str) == Some("spin")));
        assert!(std::fs::read_to_string(dir.join("1/maps.txt")).unwrap().contains("r-xp"));
        // The new window holds none of the spinning threads' samples.
        let recs = { dump(&dir.join("2")).unwrap(); records(&dir.join("2")) };
        assert!(recs.iter().all(|r| r.0 != a && r.0 != b));
        std::fs::remove_dir_all(&dir).ok();
    }
}
