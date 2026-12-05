//! Per-check memory growth from the threads that work for each check.
//!
//! A thread says which check it works for (`switch`); every page it touches for the first time from
//! then on is charged to that check. Linux counts such touches per thread as minor page faults
//! (`getrusage(RUSAGE_THREAD)`, field 10 of `/proc/self/task/TID/stat`: the same counter). The figure
//! is gross, not net: a page the allocator gives back to the system (`madvise(MADV_DONTNEED)`) and
//! touches again counts again, and a page of a mapped file counts for the thread that touches it
//! first. One fault is one page only while transparent huge pages are off for the process
//! (`huge_pages`): a huge-page fault maps 2 MiB and counts once.
//!
//! macOS counts faults per task only (`task_info(TASK_EVENTS_INFO)`); `thread_info` and
//! `proc_pidinfo(PROC_PIDTHREADINFO)` give times and states, no faults. There `available()` is false,
//! `switch` costs a thread-local read and `sample` returns nothing.
//!
//! Lock-free: fixed tables of atomics. A thread writes only its own slot; `begin_check`/`end_check`
//! and the thread switches change an account's state by compare-and-swap. `switch` makes one system
//! call and no allocation, so it may run where a thread can be stopped by force.

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

/// Threads that can work for a check at one time (check threads and pool threads), and checks with
/// an account (running ones, and ended ones whose threads still work for them).
pub const THREADS: usize = 256;
pub const CHECKS: usize = 256;

/// An account's state: threads that work for the check in the low bits, `OPEN` while the check runs.
/// 0: no thread and not running; the account is then freed and its id cleared.
const OPEN: u64 = 1 << 32;

struct Account {
    /// The check's id plus one; 0: free.
    key: AtomicU64,
    state: AtomicU64,
    /// Pages faulted by threads that have stopped working for the check, or switched since.
    banked: AtomicU64,
}

struct Slot {
    /// The thread's id (Linux TID); 0: free.
    tid: AtomicU32,
    /// Index of the account plus one; 0: none.
    acct: AtomicU32,
    /// The thread's fault count when it began to work for `acct`.
    base: AtomicU64,
    /// Odd while the thread changes `acct` or `base`.
    seq: AtomicU64,
}

#[allow(clippy::declare_interior_mutable_const)]
const ACCOUNT: Account = Account { key: AtomicU64::new(0), state: AtomicU64::new(0), banked: AtomicU64::new(0) };
#[allow(clippy::declare_interior_mutable_const)]
const SLOT: Slot = Slot { tid: AtomicU32::new(0), acct: AtomicU32::new(0), base: AtomicU64::new(0), seq: AtomicU64::new(0) };

static ACCOUNTS: [Account; CHECKS] = [ACCOUNT; CHECKS];
static SLOTS: [Slot; THREADS] = [SLOT; THREADS];
/// Switches that found no account for the check (it had ended with no thread left on it) or no
/// free slot; their faults are charged to nobody.
static UNCOUNTED_SWITCHES: AtomicU64 = AtomicU64::new(0);
/// Every page charged to some check since the process started, once the thread has switched away.
static CHARGED_PAGES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// (slot index plus one, account index plus one, check id): what this thread works for now.
    static CURRENT: Cell<(u32, u32, u64)> = const { Cell::new((0, 0, 0)) };
}

/// Whether this system counts faults per thread.
pub fn available() -> bool {
    cfg!(target_os = "linux")
}

static POOL_COVERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by the engine host when every task of Lean's pool switches to the check that created it
/// (embed/shim/lf_taskhook.c). Without it only a check's own thread and the tasks the engine
/// itself starts are counted, and a check that grows inside a theorem's proof shows nothing.
pub fn set_pool_covered(on: bool) {
    POOL_COVERED.store(on, SeqCst);
}

pub fn pool_covered() -> bool {
    available() && POOL_COVERED.load(SeqCst)
}

/// Opens the account of check `id`; its threads then charge to it once they `switch` to it.
/// False when every account is taken (the check's threads then charge to nobody).
pub fn begin_check(id: u64) -> bool {
    if !available() {
        return false;
    }
    let key = id.wrapping_add(1);
    for a in ACCOUNTS.iter() {
        if a.key.load(SeqCst) == 0 && a.state.load(SeqCst) == 0 && a.key.compare_exchange(0, key, SeqCst, SeqCst).is_ok() {
            a.banked.store(0, SeqCst);
            a.state.store(OPEN, SeqCst);
            return true;
        }
    }
    false
}

/// Check `id` has ended. Its account stays while a thread still works for it (a task that ignored
/// the cancel), so that what such a thread touches still shows. Returns the bytes charged to it
/// by the threads that have stopped working for it: all of it when none is left.
pub fn end_check(id: u64) -> Option<u64> {
    let i = find(id)?;
    let a = &ACCOUNTS[i];
    let bytes = a.banked.load(SeqCst) * page_size();
    let mut s = a.state.load(SeqCst);
    while s & OPEN != 0 {
        match a.state.compare_exchange(s, s - OPEN, SeqCst, SeqCst) {
            Ok(_) => {
                if s - OPEN == 0 {
                    a.key.store(0, SeqCst);
                }
                break;
            }
            Err(now) => s = now,
        }
    }
    Some(bytes)
}

/// Check `id` ended with its thread stopped by force: that thread will never switch away, so its
/// slot and the account are freed here. Only for a thread that cannot run again (parked or gone).
pub fn forget(id: u64) {
    let Some(i) = find(id) else { return };
    for s in SLOTS.iter() {
        if s.acct.load(SeqCst) == i as u32 + 1 {
            s.acct.store(0, SeqCst);
            s.tid.store(0, SeqCst);
        }
    }
    let a = &ACCOUNTS[i];
    a.state.store(0, SeqCst);
    a.key.store(0, SeqCst);
}

fn find(id: u64) -> Option<usize> {
    let key = id.wrapping_add(1);
    ACCOUNTS.iter().position(|a| a.key.load(SeqCst) == key)
}

/// One more thread on account `i` of check `id`, unless the account was freed meanwhile.
fn join(i: usize, id: u64) -> bool {
    let a = &ACCOUNTS[i];
    let mut s = a.state.load(SeqCst);
    loop {
        if s == 0 {
            return false;
        }
        match a.state.compare_exchange(s, s + 1, SeqCst, SeqCst) {
            Ok(_) => break,
            Err(now) => s = now,
        }
    }
    // freed and taken by another check between `find` and the increment
    if a.key.load(SeqCst) != id.wrapping_add(1) {
        part(i);
        return false;
    }
    true
}

fn part(i: usize) {
    let a = &ACCOUNTS[i];
    if a.state.fetch_sub(1, SeqCst) == 1 {
        a.key.store(0, SeqCst);
    }
}

/// The calling thread's fault count.
#[cfg(target_os = "linux")]
fn own_faults() -> u64 {
    // SAFETY: getrusage writes the struct it is given.
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_THREAD, &mut ru) != 0 {
            return 0;
        }
        ru.ru_minflt as u64
    }
}

#[cfg(not(target_os = "linux"))]
fn own_faults() -> u64 {
    0
}

#[cfg(target_os = "linux")]
fn own_tid() -> u32 {
    // The system call, not glibc's gettid(): that wrapper is glibc 2.30, newer than the release's minimum.
    // SAFETY: plain system call.
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

#[cfg(not(target_os = "linux"))]
fn own_tid() -> u32 {
    0
}

/// From now on the calling thread works for check `id` (0: for no check). Returns the check it
/// worked for until now, to be passed back to `switch` when this piece of work ends, so that work
/// nested in other work (a synchronous task run inline) gives the thread back to the outer check.
pub fn switch(id: u64) -> u64 {
    let (slot, acct, prev) = CURRENT.with(|c| c.get());
    if prev == id || !available() {
        return prev;
    }
    let now = own_faults();
    let mut slot = slot;
    if acct != 0 {
        let s = &SLOTS[slot as usize - 1];
        let d = now.saturating_sub(s.base.load(SeqCst));
        ACCOUNTS[acct as usize - 1].banked.fetch_add(d, SeqCst);
        CHARGED_PAGES.fetch_add(d, SeqCst);
    }
    let next = if id == 0 {
        0
    } else {
        match find(id) {
            Some(i) if join(i, id) => i as u32 + 1,
            _ => {
                UNCOUNTED_SWITCHES.fetch_add(1, SeqCst);
                0
            }
        }
    };
    if next != 0 && slot == 0 {
        let tid = own_tid();
        match SLOTS.iter().position(|s| s.tid.load(SeqCst) == 0 && s.tid.compare_exchange(0, tid, SeqCst, SeqCst).is_ok()) {
            Some(i) => slot = i as u32 + 1,
            None => {
                UNCOUNTED_SWITCHES.fetch_add(1, SeqCst);
                part(next as usize - 1);
            }
        }
    }
    let next = if slot == 0 { 0 } else { next };
    if slot != 0 {
        let s = &SLOTS[slot as usize - 1];
        s.seq.fetch_add(1, SeqCst);
        s.acct.store(next, SeqCst);
        s.base.store(now, SeqCst);
        s.seq.fetch_add(1, SeqCst);
        if next == 0 {
            s.tid.store(0, SeqCst);
            slot = 0;
        }
    }
    if acct != 0 {
        part(acct as usize - 1);
    }
    // A thread without an account or a slot is charged to nobody and counts as working for no check.
    CURRENT.with(|c| c.set(if next == 0 { (0, 0, 0) } else { (slot, next, id) }));
    prev
}

/// The check the calling thread works for now (0: none).
pub fn current() -> u64 {
    CURRENT.with(|c| c.get().2)
}

/// Calls `f(slot, tid, check id)` for every thread that works for a check now. No allocation, no
/// lock; a thread that switches meanwhile may be seen with its old or its new check, or not at all.
pub fn each_thread(mut f: impl FnMut(usize, u32, u64)) {
    for (i, s) in SLOTS.iter().enumerate() {
        let tid = s.tid.load(SeqCst);
        let acct = s.acct.load(SeqCst);
        if tid == 0 || acct == 0 {
            continue;
        }
        let key = ACCOUNTS[acct as usize - 1].key.load(SeqCst);
        if key != 0 {
            f(i, tid, key.wrapping_sub(1));
        }
    }
}

/// The check thread `tid` works for now, if any.
pub fn check_of(tid: u32) -> Option<u64> {
    let mut found = None;
    each_thread(|_, t, id| {
        if t == tid {
            found = Some(id);
        }
    });
    found
}

/// Processor time thread `tid` of this process has used, in nanoseconds: its CPU clock
/// (`MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED)`). One system call, no allocation.
#[cfg(target_os = "linux")]
pub fn thread_cpu_ns(tid: u32) -> Option<u64> {
    let clock: libc::clockid_t = (!(tid as libc::clockid_t) << 3) | 6;
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes only `ts`; an unknown clock is an error, not undefined behaviour.
    (unsafe { libc::clock_gettime(clock, &mut ts) } == 0).then(|| ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
}

#[cfg(not(target_os = "linux"))]
pub fn thread_cpu_ns(_tid: u32) -> Option<u64> {
    None
}

/// Checks whose threads were given up (cancelled, and still running after the grace): a ring of the
/// latest `GIVEN_UP` ids plus one (0: free). Read by the runtime's allocation hook
/// (`lf_alloc_slow_hook` in embed/src/threadmem.rs), which parks a thread that still works for one of
/// them when it next needs fresh memory. Lock-free and allocation-free.
const GIVEN_UP: usize = 256;
static GIVEN_UP_IDS: [AtomicU64; GIVEN_UP] = [const { AtomicU64::new(0) }; GIVEN_UP];
static GIVEN_UP_NEXT: AtomicU64 = AtomicU64::new(0);
static PARKED: AtomicU64 = AtomicU64::new(0);
/// Counts `give_up` calls that added an id; bumped after the id is stored.
static GIVEN_UP_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The last (check, generation) for which this thread scanned the ring and found nothing. The
    /// allocation hook runs about 200,000 times per CPU second and a scan reads 32 cache lines, so a
    /// thread whose check is not given up scans once per generation, not once per call. Const, no
    /// destructor: reading it allocates nothing.
    static NOT_GIVEN_UP: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, u64::MAX)) };
}

/// Check `id`'s threads were given up: from now on each of them is parked at its next slow allocation
/// (where the runtime has the hook).
pub fn give_up(id: u64) {
    if is_given_up(id) {
        return;
    }
    let i = GIVEN_UP_NEXT.fetch_add(1, SeqCst) as usize % GIVEN_UP;
    GIVEN_UP_IDS[i].store(id.wrapping_add(1), SeqCst);
    // after the id is in the ring: a hook that scanned too early sees the new generation and scans again
    GIVEN_UP_GEN.fetch_add(1, SeqCst);
}

/// Whether check `id` is in the given-up ring.
pub fn is_given_up(id: u64) -> bool {
    let key = id.wrapping_add(1);
    id != 0 && GIVEN_UP_IDS.iter().any(|k| k.load(SeqCst) == key)
}

/// The allocation hook's decision for a thread working for check `tag`: true parks the thread for
/// good (and counts it).
pub fn park_on_alloc(tag: u64) -> bool {
    if tag == 0 {
        return false;
    }
    // The generation is read before the scan: a `give_up` the scan misses stores its id and then
    // bumps the generation, both after this load, so the pair kept below is stale at the next call
    // and that call scans again. A given-up check parks at most one slow path later than a scan on
    // every call would park it.
    let gen = GIVEN_UP_GEN.load(SeqCst);
    if NOT_GIVEN_UP.get() == (tag, gen) {
        return false;
    }
    let park = is_given_up(tag);
    if park {
        PARKED.fetch_add(1, SeqCst);
    } else {
        NOT_GIVEN_UP.set((tag, gen));
    }
    park
}

/// Threads parked by the allocation hook since the process started.
pub fn parked_threads() -> u64 {
    PARKED.load(SeqCst)
}

static PARK_DEFERRED_HELD: AtomicU64 = AtomicU64::new(0);

/// A thread of given-up check `tag` reached the allocation hook holding a lock (the host's count): it
/// is not parked there, but at a later slow path with nothing held, so that no lock stays taken for
/// good (fA3: a header pass waited 300 s on what a parked thread held). Returns whether it was given
/// up (counted then).
pub fn park_deferred_held(tag: u64) -> bool {
    let given_up = is_given_up(tag);
    if given_up {
        PARK_DEFERRED_HELD.fetch_add(1, SeqCst);
    }
    given_up
}

/// How many times `park_deferred_held` put off a park since the process started.
pub fn parks_deferred_held() -> u64 {
    PARK_DEFERRED_HELD.load(SeqCst)
}

/// The checks whose thread is in its header pass, plus one (0: free entry). Their threads do the shared
/// import and resolve the loading promise other checks of the header wait on: such a check is not
/// marked given up (`give_up`) while it is here; the scheduler marks it once it has left.
const HEADER: usize = 256;
static IN_HEADER: [AtomicU64; HEADER] = [const { AtomicU64::new(0) }; HEADER];

/// Check `id`'s thread begins its header pass. The entry to pass to `header_pass_end`; None when the
/// table is full (the check then counts as in no header pass).
pub fn header_pass_begin(id: u64) -> Option<usize> {
    (0..HEADER).find(|&i| IN_HEADER[i].compare_exchange(0, id.wrapping_add(1), SeqCst, SeqCst).is_ok())
}

pub fn header_pass_end(entry: Option<usize>) {
    if let Some(i) = entry {
        IN_HEADER[i].store(0, SeqCst);
    }
}

/// Whether check `id`'s thread is in its header pass.
pub fn in_header_pass(id: u64) -> bool {
    let key = id.wrapping_add(1);
    IN_HEADER.iter().any(|k| k.load(SeqCst) == key)
}

/// Processor time of the whole process, and of the calling thread, in nanoseconds. No allocation.
pub fn process_cpu_ns() -> u64 {
    clock_ns(libc::CLOCK_PROCESS_CPUTIME_ID)
}

pub fn own_cpu_ns() -> u64 {
    clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
}

fn clock_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes only `ts`.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// What thread `tid` is doing, from `/proc/self/task/TID/syscall`, read without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// On a CPU or ready to run ("running").
    Running,
    /// In a futex wait: on a lock, a condition, a promise or a task of the same process.
    Futex,
    /// In another system call (a sleep, a read, a wait for a child): on something outside.
    Other(i64),
    Unknown,
}

#[cfg(target_os = "linux")]
pub fn thread_waiting(tid: u32) -> Waiting {
    let mut buf = [0u8; 256];
    let Some(len) = read_task_file(tid, b"/syscall", &mut buf) else { return Waiting::Unknown };
    let text = &buf[..len];
    if text.starts_with(b"running") {
        return Waiting::Running;
    }
    let end = text.iter().position(|b| !(b.is_ascii_digit() || *b == b'-')).unwrap_or(len);
    let Some(nr) = std::str::from_utf8(&text[..end]).ok().and_then(|t| t.parse::<i64>().ok()) else { return Waiting::Unknown };
    #[allow(clippy::unnecessary_cast)]
    let futex = libc::SYS_futex as i64;
    if nr == futex {
        Waiting::Futex
    } else {
        Waiting::Other(nr)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn thread_waiting(_tid: u32) -> Waiting {
    Waiting::Unknown
}

/// Reads `/proc/self/task/TID` + `name` into `buf`; the bytes read.
#[cfg(target_os = "linux")]
fn read_task_file(tid: u32, name: &[u8], buf: &mut [u8]) -> Option<usize> {
    let mut path = [0u8; 64];
    let mut n = 0;
    let mut put = |b: &[u8]| {
        path[n..n + b.len()].copy_from_slice(b);
        n += b.len();
    };
    put(b"/proc/self/task/");
    let mut digits = [0u8; 10];
    let mut k = digits.len();
    let mut t = tid;
    loop {
        k -= 1;
        digits[k] = b'0' + (t % 10) as u8;
        t /= 10;
        if t == 0 {
            break;
        }
    }
    put(&digits[k..]);
    put(&name[..name.len().min(32)]);
    // SAFETY: `path` is NUL-terminated (zero-filled past `n`); `buf` is ours.
    unsafe {
        let fd = libc::open(path.as_ptr() as *const libc::c_char, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let r = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        libc::close(fd);
        (r > 0).then_some(r as usize)
    }
}

/// What a check's threads have touched, as of one `Sampler::sample`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Growth {
    pub id: u64,
    /// Since `begin_check`.
    pub bytes: u64,
    /// Since the previous sample of the same sampler (all of `bytes` the first time it sees the check).
    pub delta: u64,
    /// Threads working for the check at the sample.
    pub threads: u32,
    /// The check has ended (`end_check`) but threads still work for it.
    pub ended: bool,
}

/// Reads the tables. Owned by one thread (the sampler keeps the previous figures).
pub struct Sampler {
    page: u64,
    prev: Vec<(u64, u64)>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Sampler {
        Sampler { page: page_size(), prev: Vec::new() }
    }

    /// Per check with an account: the bytes its threads touched for it first. A figure can lag by
    /// the faults of a thread that switched during the sample (they show at the next one); it is
    /// never ahead.
    pub fn sample(&mut self) -> Vec<Growth> {
        let mut out = Vec::new();
        if !available() {
            return out;
        }
        let mut pages = [0u64; CHECKS];
        let mut threads = [0u32; CHECKS];
        let mut keys = [0u64; CHECKS];
        let mut ended = [false; CHECKS];
        // banked first: a switch after this read is either still in progress below (seq) or lost
        // for this sample, never counted twice
        for (i, a) in ACCOUNTS.iter().enumerate() {
            keys[i] = a.key.load(SeqCst);
            let s = a.state.load(SeqCst);
            ended[i] = s & OPEN == 0;
            pages[i] = a.banked.load(SeqCst);
        }
        for s in SLOTS.iter() {
            let tid = s.tid.load(SeqCst);
            if tid == 0 {
                continue;
            }
            let q = s.seq.load(SeqCst);
            if q & 1 == 1 {
                continue;
            }
            let (acct, base) = (s.acct.load(SeqCst), s.base.load(SeqCst));
            if acct == 0 {
                continue;
            }
            let Some(now) = thread_faults(tid) else { continue };
            if s.seq.load(SeqCst) != q {
                continue;
            }
            let i = acct as usize - 1;
            pages[i] += now.saturating_sub(base);
            threads[i] += 1;
        }
        let mut next = Vec::new();
        for i in 0..CHECKS {
            if keys[i] == 0 || keys[i] != ACCOUNTS[i].key.load(SeqCst) {
                continue;
            }
            let id = keys[i].wrapping_sub(1);
            let bytes = pages[i] * self.page;
            let before = self.prev.iter().find(|(k, _)| *k == id).map(|(_, b)| *b);
            let delta = bytes.saturating_sub(before.unwrap_or(0));
            // a figure that lags must not go down
            next.push((id, bytes.max(before.unwrap_or(0))));
            out.push(Growth { id, bytes: bytes.max(before.unwrap_or(0)), delta, threads: threads[i], ended: ended[i] });
        }
        self.prev = next;
        out
    }
}

/// Switches whose faults were charged to nobody (no account, or the tables were full).
pub fn uncounted_switches() -> u64 {
    UNCOUNTED_SWITCHES.load(SeqCst)
}

/// Bytes charged to checks since the process started, counting each thread's share when it
/// switched away (work still in progress is not in it).
pub fn charged_bytes_total() -> u64 {
    CHARGED_PAGES.load(SeqCst) * page_size()
}

pub fn page_size() -> u64 {
    // SAFETY: plain library call.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        n as u64
    } else {
        4096
    }
}

/// Field 10 (`minflt`) of `/proc/self/task/TID/stat` (or `/proc/self/stat` for `tid` 0), read without
/// allocating.
#[cfg(target_os = "linux")]
pub fn thread_faults(tid: u32) -> Option<u64> {
    let mut path = [0u8; 48];
    let mut n = 0;
    let mut put = |b: &[u8]| {
        path[n..n + b.len()].copy_from_slice(b);
        n += b.len();
    };
    if tid == 0 {
        put(b"/proc/self/stat");
    } else {
        put(b"/proc/self/task/");
        let mut digits = [0u8; 10];
        let mut k = digits.len();
        let mut t = tid;
        loop {
            k -= 1;
            digits[k] = b'0' + (t % 10) as u8;
            t /= 10;
            if t == 0 {
                break;
            }
        }
        put(&digits[k..]);
        put(b"/stat");
    }
    let mut buf = [0u8; 512];
    // SAFETY: `path` is NUL-terminated (zero-filled past `n`); `buf` is ours.
    let len = unsafe {
        let fd = libc::open(path.as_ptr() as *const libc::c_char, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let r = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        libc::close(fd);
        if r <= 0 {
            return None;
        }
        r as usize
    };
    parse_minflt(&buf[..len])
}

#[cfg(not(target_os = "linux"))]
pub fn thread_faults(_tid: u32) -> Option<u64> {
    None
}

/// Field 10 of a `stat` line. The command name in field 2 may hold spaces and parentheses, so the
/// fields are counted from its last `)`.
fn parse_minflt(stat: &[u8]) -> Option<u64> {
    let close = stat.iter().rposition(|&c| c == b')')?;
    let field = stat[close + 1..].split(|&c| c == b' ').filter(|f| !f.is_empty()).nth(7)?;
    let mut v: u64 = 0;
    for &d in field {
        if !d.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((d - b'0') as u64)?;
    }
    Some(v)
}

/// Linux: the system's transparent-huge-page mode (`always`, `madvise` or `never`) and whether this
/// process has them turned off (`PR_GET_THP_DISABLE`). With `always` and not turned off, one fault
/// can be 2 MiB and the figures count less than was touched.
#[cfg(target_os = "linux")]
pub fn huge_pages() -> (String, bool) {
    let mode = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled").unwrap_or_default();
    let mode = mode.split_whitespace().find(|w| w.starts_with('[')).map(|w| w.trim_matches(|c| c == '[' || c == ']').to_string()).unwrap_or_default();
    // SAFETY: plain system call with integer arguments.
    let off = unsafe { libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) } == 1;
    (mode, off)
}

/// Turns transparent huge pages off for this process and the threads it creates afterwards, so
/// that one fault is one page. True when done.
#[cfg(target_os = "linux")]
pub fn turn_off_huge_pages() -> bool {
    // SAFETY: plain system call with integer arguments.
    unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn minflt_is_the_tenth_field_after_the_name() {
        assert_eq!(parse_minflt(b"4242 (lf check (2)) S 1 4242 4242 0 -1 4194560 31337 0 5 0 12 3"), Some(31337));
        assert_eq!(parse_minflt(b"garbage"), None);
    }

    fn touch(mb: usize) -> Vec<u8> {
        let mut v = vec![0u8; mb << 20];
        for i in (0..v.len()).step_by(4096) {
            v[i] = 1;
        }
        std::hint::black_box(v)
    }

    fn growth(s: &mut Sampler, id: u64) -> Growth {
        s.sample().into_iter().find(|g| g.id == id).expect("account")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_count_and_proc_agree() {
        let tid = own_tid();
        let a = own_faults();
        let p = thread_faults(tid).unwrap();
        let b = own_faults();
        assert!(a <= p && p <= b, "{a} {p} {b}");
    }

    // Ids far from those of other tests: the tables are process-wide.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_charges_the_check_it_works_for_and_only_while_it_does() {
        let (hog, quiet) = (1_000_001, 1_000_002);
        assert!(begin_check(hog) && begin_check(quiet));
        let mut s = Sampler::new();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (back, done) = std::sync::mpsc::channel::<()>();
        let quiet_thread = std::thread::spawn(move || {
            assert_eq!(switch(quiet), 0);
            back.send(()).unwrap();
            wait.recv().unwrap();
            switch(0);
        });
        done.recv().unwrap();
        let prev = switch(hog);
        let held = touch(64);
        let g = growth(&mut s, hog);
        assert!(g.bytes >= 60 << 20 && g.threads == 1, "{g:?}");
        assert!(growth(&mut s, quiet).bytes < 1 << 20);
        // nested work for another check gives the thread back afterwards
        let outer = switch(quiet);
        assert_eq!(outer, hog);
        let held2 = touch(16);
        assert_eq!(switch(outer), quiet);
        let q = growth(&mut s, quiet);
        assert!(q.bytes >= 15 << 20 && q.bytes < 18 << 20, "{q:?}");
        switch(prev);
        let after = growth(&mut s, hog).bytes;
        let more = touch(32);
        assert!(growth(&mut s, hog).bytes < after + (1 << 20), "work for no check is charged to nobody");
        go.send(()).unwrap();
        quiet_thread.join().unwrap();
        assert!(end_check(hog).unwrap() >= 60 << 20);
        end_check(quiet);
        assert!(s.sample().iter().all(|g| g.id != hog && g.id != quiet));
        drop((held, held2, more));
    }

    #[test]
    fn given_up_checks_park_their_threads_at_the_allocation_hook() {
        let (a, b) = (2_000_001, 2_000_002);
        assert!(!park_on_alloc(a) && !park_on_alloc(0));
        let before = parked_threads();
        give_up(a);
        give_up(a);
        assert!(park_on_alloc(a) && !park_on_alloc(b));
        assert_eq!(parked_threads(), before + 1);
        // a thread that found nothing for its check scans again once another check is given up,
        // and then finds its own
        assert!(!park_on_alloc(b) && !park_on_alloc(b));
        give_up(2_000_003);
        assert!(!park_on_alloc(b));
        give_up(b);
        assert!(park_on_alloc(b));
        // the ring keeps the latest ones
        for k in 0..GIVEN_UP as u64 {
            give_up(3_000_000 + k);
        }
        assert!(!is_given_up(a) && is_given_up(3_000_000 + GIVEN_UP as u64 - 1));
    }

    #[test]
    fn a_header_pass_is_known_by_check_until_it_ends() {
        let (a, b) = (4_000_001, 4_000_002);
        let e = header_pass_begin(a);
        assert!(e.is_some() && in_header_pass(a) && !in_header_pass(b));
        header_pass_end(e);
        assert!(!in_header_pass(a));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_threads_of_a_check_their_processor_time_and_what_they_wait_in() {
        let id = 1_000_021;
        assert!(begin_check(id));
        let (back, ready) = std::sync::mpsc::channel::<u32>();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let waiter = std::thread::spawn(move || {
            switch(id);
            back.send(own_tid()).unwrap();
            // a channel waits in a futex
            wait.recv().unwrap();
            switch(0);
        });
        let tid = ready.recv().unwrap();
        assert_eq!(check_of(tid), Some(id));
        let mut seen = 0;
        each_thread(|_, t, of| seen += (t == tid && of == id) as u32);
        assert_eq!(seen, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while thread_waiting(tid) != Waiting::Futex && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(thread_waiting(tid), Waiting::Futex);
        let cpu = thread_cpu_ns(tid).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(thread_cpu_ns(tid).unwrap() - cpu < 1_000_000, "a waiting thread uses no processor time");
        // the calling thread's clock moves (its own syscall file shows the read of it)
        let me = own_tid();
        #[allow(clippy::unnecessary_cast)]
        let read = libc::SYS_read as i64;
        assert_eq!(thread_waiting(me), Waiting::Other(read));
        let t0 = thread_cpu_ns(me).unwrap();
        let mut x = 0u64;
        while thread_cpu_ns(me).unwrap() < t0 + 5_000_000 {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        std::thread::sleep(Duration::from_millis(1));
        assert!(matches!(thread_waiting(tid), Waiting::Futex));
        go.send(()).unwrap();
        waiter.join().unwrap();
        assert_eq!(check_of(tid), None);
        end_check(id);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ended_check_keeps_its_account_while_a_thread_works_for_it() {
        let id = 1_000_011;
        assert!(begin_check(id));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (back, done) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            switch(id);
            back.send(()).unwrap();
            wait.recv().unwrap();
            let v = touch(8);
            switch(0);
            drop(v);
        });
        done.recv().unwrap();
        end_check(id);
        let mut s = Sampler::new();
        assert!(growth(&mut s, id).ended);
        go.send(()).unwrap();
        t.join().unwrap();
        assert!(s.sample().iter().all(|g| g.id != id), "freed with its last thread");
        assert!(begin_check(id), "the id can be used again");
        end_check(id);
    }

    /// Prints the cost of one sample with 48 threads working for 16 checks.
    #[cfg(target_os = "linux")]
    #[test]
    fn sample_cost_with_48_threads() {
        let base = 1_000_100;
        for c in 0..16 {
            assert!(begin_check(base + c));
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = std::sync::Arc::new(std::sync::Barrier::new(49));
        let threads: Vec<_> = (0..48)
            .map(|k| {
                let (stop, ready) = (stop.clone(), ready.clone());
                std::thread::spawn(move || {
                    switch(base + k % 16);
                    ready.wait();
                    while !stop.load(SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    switch(0);
                })
            })
            .collect();
        ready.wait();
        let mut s = Sampler::new();
        let rounds = 200;
        let t0 = Instant::now();
        for _ in 0..rounds {
            let g = s.sample();
            assert!(g.iter().filter(|g| g.id >= base && g.id < base + 16).all(|g| g.threads == 3), "{g:?}");
        }
        let per = t0.elapsed() / rounds;
        let t1 = Instant::now();
        let n = 100_000;
        for i in 0..n {
            let p = switch(base + (i % 16));
            switch(p);
        }
        let per_switch = t1.elapsed() / (2 * n as u32);
        eprintln!("threadmem: one sample of 48 threads / 16 checks: {per:?}; one switch: {per_switch:?}");
        stop.store(true, SeqCst);
        for t in threads {
            t.join().unwrap();
        }
        for c in 0..16 {
            end_check(base + c);
        }
        assert!(per < Duration::from_millis(5), "{per:?}");
    }

    #[test]
    fn switch_without_account_charges_nobody_and_still_nests() {
        // An id no other test opens an account for: tests run in parallel and share the accounts.
        let id = 1_000_031;
        assert_eq!(switch(id), 0);
        assert_eq!(current(), 0);
        assert_eq!(switch(0), 0);
    }
}
