//! `EmbeddedEngine`: the check engine called from Rust threads.
//!
//! Every check runs on a thread of its own, created with the stack Lean expects and never reused,
//! so nothing thread-local survives from one check to the next. The caller's thread only waits.
//! The check thread shares atomics with the rest of the process and takes no lock of ours. While it
//! checks the file's header (`HEADER_PASSES`) it cannot be stopped by force. What it may hold inside
//! Lean is the subject of `stop` below and of NOTES.md.
use crate::runtime::{self, STACK_BUFFER};
use crate::sys::{self, LeanObject, LeanRef};
use lf_core::{threadmem, CancelToken, CheckRequest, CheckResponse, Engine};
use std::cell::{Cell, UnsafeCell};
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How a check thread that ignored the cancel request is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillMode {
    /// Never force: wait for the engine however long it takes.
    None,
    /// Stop the thread in a signal handler and leave it there for ever. Nothing of the thread is
    /// torn down: its stack, its allocator heap and the Lean objects it owns stay as they are.
    Park,
    /// Stop the thread in a signal handler, jump back to its entry frame without unwinding and
    /// let it exit. Frees the stack; the allocator's thread-exit hook then runs on the heap in
    /// whatever state the thread left it.
    Escape,
    /// Experiments only: `pthread_exit` in the handler (forced unwinding on glibc).
    Exit,
    /// Experiments only: `pthread_cancel`, asynchronous type (forced unwinding on glibc).
    Cancel,
}

#[derive(Clone, Copy, Debug)]
pub struct KillPolicy {
    pub mode: KillMode,
    /// `check_with` only: how long after the cancel request the check may keep running before
    /// it is stopped. `None` leaves the timing to the caller of `Engine::kill`.
    pub grace: Option<Duration>,
    /// Stop the thread only where it provably holds no process-wide lock: not inside libc, and
    /// with the task manager and the engine's shared cells answering while it is stopped.
    /// Off = stop at the first instruction the signal finds (experiments).
    pub careful: bool,
}

impl Default for KillPolicy {
    fn default() -> Self {
        KillPolicy { mode: KillMode::Park, grace: None, careful: true }
    }
}

#[derive(Debug)]
pub struct Outcome {
    pub response: CheckResponse,
    /// The check thread was stopped by force; `response` is a decline.
    pub killed: bool,
    /// No safe place to stop the thread was found: it was left running (or blocked) and the
    /// check was given up; `response` is a decline.
    pub abandoned: bool,
    /// From the cancel request to the end of the check (either way).
    pub cancel_latency: Option<Duration>,
    /// From the first stop signal to the final stop (or to giving up).
    pub kill_latency: Option<Duration>,
    /// Stop signals sent; how many the thread refused because it was inside libc, not in its
    /// killable window, or (patched runtime) holding a runtime lock or an MT reference taken out;
    /// how many times it was resumed because the probe did not come back.
    pub stop_attempts: u32,
    pub stop_refusals: u32,
    pub stop_resumes: u32,
}

const RUNNING: u32 = 0;
const DONE: u32 = 1;
const KILLED: u32 = 2;
/// Stopped in the signal handler, waiting for `verdict`.
const STOPPED: u32 = 3;
/// The check hit a fatal fault (`fault`) inside its killable window and waits, stopped, for
/// `verdict`: `VERDICT_STAY` makes it escape (`ABORTED`), `VERDICT_RESUME` makes it end the process.
const FAULTED: u32 = 4;
/// Escaped after a fatal fault: the check's answer is stock's for it, death by SIGABRT.
const ABORTED: u32 = 5;

/// `Slot::fault`.
const FAULT_STACK: u32 = 1;
const FAULT_ABORT: u32 = 2;

const VERDICT_NONE: u32 = 0;
const VERDICT_RESUME: u32 = 1;
const VERDICT_STAY: u32 = 2;

/// Shared by one check thread, the thread waiting for it, and `kill`.
struct Slot {
    id: u64,
    state: AtomicU32,
    verdict: AtomicU32,
    refused: AtomicU32,
    mode: KillMode,
    careful: bool,
    result: UnsafeCell<Option<CheckResponse>>,
    waiter: std::thread::Thread,
    thread: UnsafeCell<libc::pthread_t>,
    kill_requested: AtomicBool,
    /// Nanoseconds since `epoch`; 0 = not yet.
    cancel_at: AtomicU64,
    epoch: Instant,
    /// Room for the platform's jump buffer (macOS arm64: 48 ints); see shim/lf_shim.c.
    jmp: UnsafeCell<[usize; JMP_WORDS]>,
    /// `FAULT_*` once the check hit a fatal fault, and where (the faulting instruction, or the
    /// caller of `abort`).
    fault: AtomicU32,
    fault_pc: AtomicUsize,
    /// Its refused stop signals by reason (`REFUSED_WHY`, with 6: outside Lean's code on its own),
    /// and where the latest refused one found the thread: for the log line of a stop.
    refused_by: [AtomicU32; 7],
    refused_pc: AtomicUsize,
    /// Where the signal that stopped it found it.
    stopped_pc: AtomicUsize,
}

unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

impl Slot {
    fn now(&self) -> u64 {
        (self.epoch.elapsed().as_nanos() as u64).max(1)
    }
}

/// Owned by the check thread: an abandoned thread outlives the call that started it.
struct Job {
    engine: LeanRef,
    file_name: Vec<u8>,
    contents: Vec<u8>,
    main_module: Vec<u8>,
    lean_path: Option<Vec<u8>>,
    /// `CheckRequest::options` joined by NUL.
    options: Vec<u8>,
    cwd: Option<CString>,
    tk: Tk,
    slot: Arc<Slot>,
    id: u64,
    /// `CHECK_ISOLATED`: no separate header pass, and never stopped by force (the import runs inside it).
    isolated: bool,
}

/// When each header pass in progress started (`mono_ns`); 0 = free entry. Only for the watchdog: header
/// passes of different headers run at the same time, and the engine makes a check that needs a header
/// another check is loading wait for that load. A thread with an entry is outside its killable window.
const HEADER_SLOTS: usize = 256;
static HEADER_PASSES: [AtomicU64; HEADER_SLOTS] = [const { AtomicU64::new(0) }; HEADER_SLOTS];

/// Takes a free entry of `HEADER_PASSES`, if there is one.
fn header_pass_begin() -> Option<usize> {
    let now = mono_ns();
    (0..HEADER_SLOTS).find(|&i| HEADER_PASSES[i].compare_exchange(0, now, SeqCst, SeqCst).is_ok())
}

fn mono_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64).max(1)
}

/// How long the oldest header pass in progress has been running, if one is. For the watchdog: an
/// import that never ends blocks every check of that header, and a full import blocks every other
/// full import (`Leanfast.Image` runs them one at a time).
pub fn import_lock_held() -> Option<Duration> {
    let now = mono_ns();
    HEADER_PASSES
        .iter()
        .map(|t| t.load(SeqCst))
        .filter(|&t| t != 0)
        .map(|t| Duration::from_nanos(now.saturating_sub(t)))
        .max()
}

thread_local! {
    /// Non-null exactly while this thread is inside the engine and may be stopped by force.
    /// Read by the signal handler: plain data, const-initialised, no destructor.
    static KILLABLE: Cell<*const Slot> = const { Cell::new(std::ptr::null()) };
    /// A check thread's stack guard, `[low, high)`; (0, 0) on other threads. For `on_fault`.
    static GUARD: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Running checks, for `kill(id)`. Fixed size, no lock: an entry is a pointer to a live `Slot`
/// plus a count of `kill` calls currently looking at it; the owner clears the pointer and waits
/// for the count to drain before the slot goes away.
const REGISTRY_SIZE: usize = 256;

struct Entry {
    slot: AtomicPtr<Slot>,
    readers: AtomicU32,
}

struct Registry([Entry; REGISTRY_SIZE]);

impl Registry {
    fn new() -> Self {
        Registry(std::array::from_fn(|_| Entry {
            slot: AtomicPtr::new(std::ptr::null_mut()),
            readers: AtomicU32::new(0),
        }))
    }

    fn insert(&self, slot: &Arc<Slot>) -> Option<usize> {
        let p = Arc::as_ptr(slot) as *mut Slot;
        let start = slot.id as usize % REGISTRY_SIZE;
        for k in 0..REGISTRY_SIZE {
            let i = (start + k) % REGISTRY_SIZE;
            if self.0[i].slot.compare_exchange(std::ptr::null_mut(), p, SeqCst, SeqCst).is_ok() {
                return Some(i);
            }
        }
        None
    }

    fn remove(&self, i: usize) {
        self.0[i].slot.store(std::ptr::null_mut(), SeqCst);
        while self.0[i].readers.load(SeqCst) != 0 {
            std::hint::spin_loop();
        }
    }

    /// Asks the thread waiting for check `id` to stop its check thread. Does not block.
    fn kill(&self, id: u64) -> bool {
        let mut found = false;
        for e in &self.0 {
            e.readers.fetch_add(1, SeqCst);
            let p = e.slot.load(SeqCst);
            if !p.is_null() && unsafe { (*p).id } == id {
                note_cancelled(id);
                unsafe {
                    (*p).kill_requested.store(true, SeqCst);
                    (*p).waiter.unpark();
                }
                found = true;
            }
            e.readers.fetch_sub(1, SeqCst);
        }
        found
    }
}

/// Checks whose cancel was requested (by their token or by `kill`): a ring of the latest
/// `CANCELLED_RING` ids plus one (0: free), for the engine's Lean code (`lf_check_cancelled`), which
/// stops shared work that only stopped checks wanted (Leanfast/Image.lean, `primeUnwanted`).
const CANCELLED_RING: usize = 256;
static CANCELLED_IDS: [AtomicU64; CANCELLED_RING] = [const { AtomicU64::new(0) }; CANCELLED_RING];
static CANCELLED_NEXT: AtomicUsize = AtomicUsize::new(0);

fn note_cancelled(id: u64) {
    if id == 0 || lf_check_cancelled(id) != 0 {
        return;
    }
    let i = CANCELLED_NEXT.fetch_add(1, SeqCst) % CANCELLED_RING;
    CANCELLED_IDS[i].store(id.wrapping_add(1), SeqCst);
}

/// Whether check `id`'s cancel was requested (one of the latest `CANCELLED_RING`). Lock-free, no
/// allocation.
#[no_mangle]
pub extern "C" fn lf_check_cancelled(id: u64) -> u8 {
    let key = id.wrapping_add(1);
    (id != 0 && CANCELLED_IDS.iter().any(|k| k.load(SeqCst) == key)) as u8
}

/// A check's Lean cancel token (`IO.CancelToken`, which holds a promise). Setting it, and letting go
/// of its last reference (freeing an unresolved promise resolves it), resolves the promise, and
/// the runtime then runs every synchronous continuation waiting on it right there, one inside the
/// other (lr-tasks `publish` -> `execute(Mode::Sync)`): Lean code, as deep as the chain goes. The
/// threads that do either are mostly not Lean's: the server's scheduler (`CancelToken::cancel` on a
/// timeout, a memory cut, a stall) and its check workers, on Rust's 2 MiB stacks, never registered
/// with Lean (no `check_stack` bounds). That is how lf-sched overflowed its stack on lts-check-1
/// (2026-12-06 17:32Z). So both happen on one thread of the engine's own (`Chores`), with a large
/// stack and registered with Lean; the caller only queues them.
pub(crate) struct Tk(std::mem::ManuallyDrop<LeanRef>);

impl Tk {
    fn new() -> Tk {
        Tk(std::mem::ManuallyDrop::new(LeanRef(unsafe { sys::lf_shim_cancel_new() })))
    }

    fn ptr(&self) -> *mut LeanObject {
        self.0.ptr()
    }

    /// Sets the token on the chores thread, then marks the check cancelled for the engine's Lean code
    /// (`note_cancelled`: after the token, see `check_mode`) and wakes its waiter.
    fn set_then_wake(self, slot: Arc<Slot>) {
        let tk = self.into_ref();
        match chores() {
            Some(c) => c.push(Chore::Cancel { tk, slot }),
            None => Chore::Cancel { tk, slot }.run(),
        }
    }

    fn into_ref(self) -> LeanRef {
        let mut me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `me` is never dropped, so the reference is taken out exactly once.
        unsafe { std::mem::ManuallyDrop::take(&mut me.0) }
    }
}

impl Clone for Tk {
    fn clone(&self) -> Tk {
        Tk(std::mem::ManuallyDrop::new((*self.0).clone()))
    }
}

impl Drop for Tk {
    fn drop(&mut self) {
        // SAFETY: taken once, here.
        let r = unsafe { std::mem::ManuallyDrop::take(&mut self.0) };
        match chores() {
            Some(c) if !ON_CHORES.with(|o| o.get()) => c.push(Chore::Release(r)),
            _ => drop(r),
        }
    }
}

enum Chore {
    Cancel { tk: LeanRef, slot: Arc<Slot> },
    Release(LeanRef),
}

impl Chore {
    fn run(self) {
        match self {
            Chore::Cancel { tk, slot } => {
                unsafe { sys::lf_shim_cancel_set(tk.ptr()) };
                note_cancelled(slot.id);
                slot.waiter.unpark();
                drop(tk);
            }
            Chore::Release(r) => drop(r),
        }
    }
}

/// The thread that sets and lets go of cancel tokens (`Tk`). One thread, fed lock-free.
pub(crate) struct Chores {
    inbox: lf_core::sync::Inbox<Chore>,
    epoch: Instant,
    /// Nanoseconds since `epoch` + 1 at which the chore that runs now started; 0 = idle.
    busy_since: AtomicU64,
    queued: AtomicU64,
    done: AtomicU64,
    /// Chores that took longer than `CHORE_SLOW` (each also logged).
    slow: AtomicU64,
    longest_ns: AtomicU64,
}

/// Reserved address space only: what the synchronous continuations of a token use, touched only as
/// deep as they go. Lean's own bound (`check_stack`) is the runtime's thread stack (`lf_shim_start`).
const CHORES_STACK: usize = 256 << 20;
const CHORE_SLOW: Duration = Duration::from_secs(1);

static CHORES: std::sync::OnceLock<Arc<Chores>> = std::sync::OnceLock::new();

thread_local! {
    static ON_CHORES: Cell<bool> = const { Cell::new(false) };
}

fn chores() -> Option<&'static Arc<Chores>> {
    CHORES.get()
}

impl Chores {
    /// Starts the thread once per process (later calls return the running one).
    fn start(stack: usize) -> Result<&'static Arc<Chores>, String> {
        if let Some(c) = CHORES.get() {
            return Ok(c);
        }
        let me = Arc::new(Chores {
            inbox: lf_core::sync::Inbox::new(),
            epoch: Instant::now(),
            busy_since: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            done: AtomicU64::new(0),
            slow: AtomicU64::new(0),
            longest_ns: AtomicU64::new(0),
        });
        let c = me.clone();
        std::thread::Builder::new()
            .name("lean-cancel".into())
            .stack_size(stack.max(CHORES_STACK))
            .spawn(move || {
                unsafe { sys::lf_shim_thread_enter() };
                ON_CHORES.with(|o| o.set(true));
                let mut buf = std::collections::VecDeque::new();
                loop {
                    c.inbox.drain(&mut buf);
                    while let Some(chore) = buf.pop_front() {
                        let t0 = Instant::now();
                        c.busy_since.store(ns(t0.duration_since(c.epoch)) + 1, SeqCst);
                        let what = match &chore {
                            Chore::Cancel { slot, .. } => format!("setting the cancel token of check {}", slot.id),
                            Chore::Release(_) => "letting go of a cancel token".to_string(),
                        };
                        chore.run();
                        let took = t0.elapsed();
                        c.busy_since.store(0, SeqCst);
                        c.done.fetch_add(1, SeqCst);
                        c.longest_ns.fetch_max(ns(took), SeqCst);
                        if took >= CHORE_SLOW {
                            c.slow.fetch_add(1, SeqCst);
                            engine_log(&format!("lean-cancel: {what} took {:.1} s (its synchronous continuations ran on this thread)", took.as_secs_f64()));
                        }
                    }
                    c.inbox.park(None);
                }
            })
            .map_err(|e| format!("cannot start the cancel-token thread: {e}"))?;
        let _ = CHORES.set(me);
        Ok(CHORES.get().expect("set above"))
    }

    fn push(&self, chore: Chore) {
        self.queued.fetch_add(1, SeqCst);
        self.inbox.push(chore);
    }

    fn json(&self) -> String {
        let busy = self.busy_since.load(SeqCst);
        let busy_ms = if busy == 0 { 0.0 } else { (ns(self.epoch.elapsed()).saturating_sub(busy - 1)) as f64 / 1e6 };
        let done = self.done.load(SeqCst);
        format!(
            "{{\"queued\":{},\"done\":{done},\"waiting\":{},\"busy_ms\":{busy_ms:.1},\"slow\":{},\"longest_ms\":{:.1}}}",
            self.queued.load(SeqCst),
            self.queued.load(SeqCst).saturating_sub(done),
            self.slow.load(SeqCst),
            self.longest_ns.load(SeqCst) as f64 / 1e6
        )
    }
}

fn ns(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

thread_local! {
    /// The check whose header pass this thread runs (0: none). The pass works for no check (what an
    /// import touches is shared), but the index builds it queues are wanted by this check.
    static HEADER_ASKER: Cell<u64> = const { Cell::new(0) };
}

/// The check that wants what the calling thread asks for: the one it works for, else the one whose
/// header pass it runs; 0 for neither. For Lean code that notes who wants a shared index build
/// (lean/Leanfast/Image.lean, `primeUnwanted`).
#[no_mangle]
pub extern "C" fn lf_check_asker() -> u64 {
    match crate::threadmem::lf_tm_current() {
        0 => HEADER_ASKER.with(|h| h.get()),
        c => c,
    }
}

/// A helper thread that walks the process-wide structures of Lean's runtime on request. If a
/// stopped thread holds one of them the walk does not come back, and the stopped thread is
/// resumed instead of being left there.
struct Prober {
    requested: AtomicU64,
    answered: AtomicU64,
    thread: std::thread::Thread,
}

impl Prober {
    fn start(engine: LeanRef, stack: usize) -> Result<Arc<Prober>, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<Prober>>();
        let handle = std::thread::Builder::new()
            .name("lean-probe".into())
            .stack_size(stack)
            .spawn(move || {
                let me = rx.recv().expect("prober");
                unsafe { sys::lf_shim_thread_enter() };
                loop {
                    let want = me.requested.load(SeqCst);
                    if me.answered.load(SeqCst) == want {
                        std::thread::park();
                        continue;
                    }
                    unsafe {
                        sys::lf_shim_probe(engine.ptr());
                        probe_loader();
                    }
                    me.answered.store(want, SeqCst);
                }
            })
            .map_err(|e| format!("cannot spawn the probe thread: {e}"))?;
        let p = Arc::new(Prober {
            requested: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            thread: handle.thread().clone(),
        });
        tx.send(p.clone()).map_err(|_| "probe thread died".to_string())?;
        Ok(p)
    }

    /// True if a full walk that started after this call completed within `timeout`.
    fn probe(&self, timeout: Duration) -> bool {
        let want = self.requested.fetch_add(1, SeqCst) + 1;
        self.thread.unpark();
        let end = Instant::now() + timeout;
        while self.answered.load(SeqCst) < want {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
        true
    }
}

/// The dynamic loader's lock (taken by `dlopen`, and by C++ exception unwinding through
/// `dl_iterate_phdr`).
#[cfg(target_os = "linux")]
unsafe fn probe_loader() {
    unsafe extern "C" fn stop(_: *mut libc::dl_phdr_info, _: usize, _: *mut c_void) -> c_int {
        1
    }
    libc::dl_iterate_phdr(Some(stop), std::ptr::null_mut());
}

#[cfg(not(target_os = "linux"))]
unsafe fn probe_loader() {}

const JMP_WORDS: usize = 32;

/// A running check as the memory thread sees it.
struct Watch {
    id: u64,
    tk: Tk,
    /// The engine's estimate of what the check holds, as of the last round.
    bytes: AtomicU64,
}

/// A helper thread for everything about memory that runs Lean code, so that the thread which asks
/// (the server's scheduler) never waits for the engine: every `SAMPLE_EVERY` it asks the engine
/// what each running check holds, and it passes on release requests and the checks given up.
/// Its locks are held for a few instructions and never by a check thread.
struct Memory {
    watched: Mutex<Vec<Arc<Watch>>>,
    /// Tokens of checks whose thread never leaves the engine.
    given_up: Mutex<Vec<Tk>>,
    /// Their tags, for the allocator's reclaim once the engine has forgotten them (`crate::reclaim`).
    reclaims: Mutex<Vec<crate::reclaim::Pending>>,
    release: AtomicBool,
    /// From a request to release until that release and the trim after it are through.
    releasing: AtomicBool,
    /// `Leanfast.Engine.status` as of the last round: a JSON object.
    engine_status: Mutex<String>,
    released_bytes: AtomicU64,
    releases: AtomicU64,
    /// The allocator's give-back (`lf_core::allocstat::give_back`): its delayed purge every
    /// `PURGE_IDLE` while no check runs, a trim after each release, and what they gave back.
    purges: AtomicU64,
    purged_bytes: AtomicU64,
    trims: AtomicU64,
    trimmed_bytes: AtomicU64,
    thread: std::thread::Thread,
}

const SAMPLE_EVERY: Duration = Duration::from_millis(200);
const SAMPLE_IDLE: Duration = Duration::from_secs(2);
/// lr-alloc purges by itself on its slow paths while threads allocate; with every check thread idle,
/// nobody allocates, and the host calls the purge about every half of its delay (1000 ms).
const PURGE_IDLE: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Memory {
    fn start(engine: LeanRef, stack: usize) -> Result<Arc<Memory>, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<Memory>>();
        let handle = std::thread::Builder::new()
            .name("lean-memory".into())
            .stack_size(stack)
            .spawn(move || {
                let me = rx.recv().expect("memory thread");
                unsafe { sys::lf_shim_thread_enter() };
                let mut log = crate::threadmem::MemLog::from_env();
                let give_back = lf_core::allocstat::give_back();
                let mut last_round: Option<std::time::Instant> = None;
                loop {
                    let release = me.release.swap(false, SeqCst);
                    if release {
                        me.releasing.store(true, SeqCst);
                        let freed = unsafe { sys::lf_shim_release_memory(engine.ptr()) };
                        me.released_bytes.fetch_add(freed, SeqCst);
                        me.releases.fetch_add(1, SeqCst);
                        // what the released states held is free now: back to the system
                        if let Some(g) = give_back {
                            let t0 = std::time::Instant::now();
                            let bytes = g.trim(0);
                            me.trims.fetch_add(1, SeqCst);
                            me.trimmed_bytes.fetch_add(bytes, SeqCst);
                            engine_log(&format!(
                                "memory release: the engine let go of {} MB of states; the allocator gave back {} MB (lr_alloc_trim) in {} ms",
                                freed >> 20,
                                bytes >> 20,
                                t0.elapsed().as_millis()
                            ));
                        }
                        // what the engine's references held before and after, and the allocator's live
                        // bytes around the release (Leanfast.Engine.releaseCounted)
                        let report = unsafe { sys::take_string(sys::lf_shim_release_report(engine.ptr())) };
                        engine_log(&format!("memory release census: {report}"));
                        // asked again meanwhile: still releasing until that round is through
                        me.releasing.store(me.release.load(SeqCst), SeqCst);
                    }
                    let idle = lock(&me.watched).is_empty();
                    if let (Some(g), true) = (give_back, idle) {
                        let bytes = g.purge();
                        me.purges.fetch_add(1, SeqCst);
                        me.purged_bytes.fetch_add(bytes, SeqCst);
                    }
                    let given_up = std::mem::take(&mut *lock(&me.given_up));
                    for tk in &given_up {
                        unsafe { sys::lf_shim_forget_check(engine.ptr(), tk.ptr()) };
                    }
                    // the engine holds nothing of those checks any more: the allocator may take back
                    // what their stopped threads held (E2), or again later while one of them still runs
                    let pending = std::mem::take(&mut *lock(&me.reclaims));
                    let mut again = Vec::new();
                    for mut p in pending {
                        match p.try_now() {
                            crate::reclaim::Tried::Done(line) | crate::reclaim::Tried::Failed(line) => engine_log(&line),
                            crate::reclaim::Tried::Again => again.push(p),
                        }
                    }
                    let waiting = !again.is_empty();
                    lock(&me.reclaims).extend(again);
                    // with nothing running, the rest once per `SAMPLE_IDLE` (it runs Lean code)
                    if idle && !release && given_up.is_empty() && give_back.is_some() && last_round.is_some_and(|t| t.elapsed() < SAMPLE_IDLE) {
                        std::thread::park_timeout(PURGE_IDLE);
                        continue;
                    }
                    last_round = Some(std::time::Instant::now());
                    let running = lock(&me.watched).clone();
                    for w in &running {
                        w.bytes.store(unsafe { sys::lf_shim_check_memory(engine.ptr(), w.tk.ptr()) }, SeqCst);
                    }
                    if let Some(log) = log.as_mut() {
                        log.round(running.iter().map(|w| (w.id, w.bytes.load(SeqCst))));
                    }
                    let status = unsafe { sys::take_string(sys::lf_shim_engine_status(engine.ptr())) };
                    *lock(&me.engine_status) = status;
                    std::thread::park_timeout(match (running.is_empty(), give_back.is_some() || waiting) {
                        (false, _) => SAMPLE_EVERY,
                        (true, true) => PURGE_IDLE,
                        (true, false) => SAMPLE_IDLE,
                    });
                }
            })
            .map_err(|e| format!("cannot spawn the memory thread: {e}"))?;
        let m = Arc::new(Memory {
            watched: Mutex::new(Vec::new()),
            given_up: Mutex::new(Vec::new()),
            reclaims: Mutex::new(Vec::new()),
            release: AtomicBool::new(false),
            releasing: AtomicBool::new(false),
            engine_status: Mutex::new(String::new()),
            released_bytes: AtomicU64::new(0),
            releases: AtomicU64::new(0),
            purges: AtomicU64::new(0),
            purged_bytes: AtomicU64::new(0),
            trims: AtomicU64::new(0),
            trimmed_bytes: AtomicU64::new(0),
            thread: handle.thread().clone(),
        });
        tx.send(m.clone()).map_err(|_| "memory thread died".to_string())?;
        Ok(m)
    }
}

/// Keeps trying to stop the check threads that `stop` gave up on (mode `Park`): the call that
/// started the check has returned, but a thread that computes on is still the reason it was to
/// be stopped. A thread that ends by itself meanwhile is joined.
struct Reaper {
    queue: Mutex<Vec<Arc<Slot>>>,
    parked_later: AtomicU64,
    ended_later: AtomicU64,
    /// Held checks that are inert now: the threads that work for it used less than `INERT_CPU` of
    /// processor over `INERT_AFTER` (a pool thread parked by the allocation hook, and the check thread
    /// waiting for its task). They grow nothing: not counted by `abandoned_threads`, so that the
    /// watchdog restarts only for threads that run on and cannot be stopped.
    inert: AtomicU64,
    /// Held checks that became inert since the start (a check that runs again and goes still twice
    /// counts twice).
    went_inert: AtomicU64,
    thread: std::thread::Thread,
}

/// The window over which a held check's processor time is measured (`INERT_CPU`).
/// How long a check that returned after its cancel waits for the tasks of Lean's pool that still work
/// for it to end by themselves before they are marked to park (`run`, orphans).
const ORPHAN_GRACE: Duration = Duration::from_millis(250);

/// What the tag of a check that returned after its cancel may still hold, with nothing of it running,
/// before it is reclaimed (`run`).
const LEFT_AFTER_CANCEL: u64 = 16 << 20;

const INERT_AFTER: Duration = Duration::from_secs(1);
/// An inert check is sent a stop signal this often (each one interrupts its futex waits for nothing).
const INERT_TRY_EVERY: Duration = Duration::from_secs(1);

/// The processor time the threads working for check `id` have used so far, in nanoseconds, and
/// how many there are (0: none is tagged for it).
fn check_cpu_ns(id: u64) -> (u64, usize) {
    let mut tids = Vec::new();
    threadmem::each_thread(|_, tid, check| {
        if check == id {
            tids.push(tid);
        }
    });
    (tids.iter().filter_map(|&t| threadmem::thread_cpu_ns(t)).sum(), tids.len())
}

/// A held check is inert when its threads used less than this processor time over `INERT_AFTER`.
const INERT_CPU: Duration = Duration::from_millis(20);

struct Held {
    slot: Arc<Slot>,
    /// Start of the present window and the threads' processor time then.
    window: Option<(Instant, u64)>,
    inert: bool,
    next_try: Instant,
}

const REAP_EVERY: Duration = Duration::from_millis(100);
/// More patient than `stop`: nobody waits for the reaper, and on a loaded machine neither the
/// signal nor the probe comes back within `stop`'s limits.
const REAP_SIGNAL_WAIT: Duration = Duration::from_millis(500);
const REAP_PROBE_BUDGET: Duration = Duration::from_millis(500);

impl Reaper {
    fn start(prober: Arc<Prober>) -> Result<Arc<Reaper>, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<Reaper>>();
        let handle = std::thread::Builder::new()
            .name("lean-reaper".into())
            .spawn(move || {
                let me = rx.recv().expect("reaper thread");
                let mut held: Vec<Held> = Vec::new();
                loop {
                    let now = Instant::now();
                    held.extend(lock(&me.queue).drain(..).map(|slot| Held { slot, window: None, inert: false, next_try: now }));
                    held.retain_mut(|h| {
                        let slot = &h.slot;
                        let thread = unsafe { *slot.thread.get() };
                        let state = slot.state.load(SeqCst);
                        if matches!(state, DONE | KILLED) && h.inert {
                            me.inert.fetch_sub(1, SeqCst);
                        }
                        match state {
                            DONE => {
                                unsafe { libc::pthread_join(thread, std::ptr::null_mut()) };
                                me.ended_later.fetch_add(1, SeqCst);
                                engine_log(&format!("check {}: its given-up thread ended by itself", slot.id));
                                false
                            }
                            KILLED => {
                                unsafe { libc::pthread_detach(thread) };
                                me.parked_later.fetch_add(1, SeqCst);
                                engine_log(&format!("check {}: its given-up thread was stopped by the reaper", slot.id));
                                false
                            }
                            _ => {
                                let now = Instant::now();
                                // Inert: its threads (a pool thread parked by the allocation hook, the
                                // check thread waiting for its task, whether in a futex or a sleep loop)
                                // used next to no processor over a whole window.
                                let (cpu, threads) = check_cpu_ns(slot.id);
                                match h.window {
                                    _ if threads == 0 => h.window = None,
                                    None => h.window = Some((now, cpu)),
                                    Some((from, cpu0)) if now.duration_since(from) >= INERT_AFTER => {
                                        let used = Duration::from_nanos(cpu.saturating_sub(cpu0));
                                        let quiet = used < INERT_CPU;
                                        if quiet && !h.inert {
                                            h.inert = true;
                                            me.inert.fetch_add(1, SeqCst);
                                            me.went_inert.fetch_add(1, SeqCst);
                                            engine_log(&format!(
                                                "check {}: its {threads} thread(s) used {} ms of processor in {} ms (parked or waiting): \
                                                 inert, not counted as a given-up thread that runs",
                                                slot.id,
                                                used.as_millis(),
                                                now.duration_since(from).as_millis()
                                            ));
                                        } else if !quiet && h.inert {
                                            h.inert = false;
                                            me.inert.fetch_sub(1, SeqCst);
                                            engine_log(&format!(
                                                "check {}: its threads used {} ms of processor in {} ms: counted as given up again",
                                                slot.id,
                                                used.as_millis(),
                                                now.duration_since(from).as_millis()
                                            ));
                                        }
                                        h.window = Some((now, cpu));
                                    }
                                    Some(_) => {}
                                }
                                if now >= h.next_try {
                                    stop_once(&prober, slot, thread, REAP_SIGNAL_WAIT, REAP_PROBE_BUDGET);
                                    h.next_try = if h.inert { Instant::now() + INERT_TRY_EVERY } else { Instant::now() };
                                }
                                true
                            }
                        }
                    });
                    if held.is_empty() {
                        std::thread::park();
                    } else {
                        std::thread::park_timeout(REAP_EVERY);
                    }
                }
            })
            .map_err(|e| format!("cannot spawn the reaper thread: {e}"))?;
        let r = Arc::new(Reaper {
            queue: Mutex::new(Vec::new()),
            parked_later: AtomicU64::new(0),
            ended_later: AtomicU64::new(0),
            inert: AtomicU64::new(0),
            went_inert: AtomicU64::new(0),
            thread: handle.thread().clone(),
        });
        tx.send(r.clone()).map_err(|_| "reaper thread died".to_string())?;
        Ok(r)
    }
}

/// One try to stop a check thread for good: signal it; if it stops in the handler, let it stay
/// there when the probe comes back and resume it otherwise. Returns whether it is stopped.
fn stop_once(prober: &Prober, slot: &Slot, thread: libc::pthread_t, signal_wait: Duration, probe_budget: Duration) -> bool {
    let wait_for = |pred: &dyn Fn() -> bool, limit: Duration| {
        let end = Instant::now() + limit;
        while !pred() && Instant::now() < end {
            std::thread::sleep(Duration::from_micros(50));
        }
        pred()
    };
    if slot.state.load(SeqCst) != RUNNING {
        return slot.state.load(SeqCst) == KILLED;
    }
    let refused_before = slot.refused.load(SeqCst);
    slot.verdict.store(VERDICT_NONE, SeqCst);
    unsafe { libc::pthread_kill(thread, KILL_SIGNAL) };
    wait_for(
        &|| slot.state.load(SeqCst) != RUNNING || slot.refused.load(SeqCst) != refused_before,
        signal_wait,
    );
    if slot.state.load(SeqCst) != STOPPED {
        return false;
    }
    if !slot.careful || prober.probe(probe_budget) {
        slot.verdict.store(VERDICT_STAY, SeqCst);
        return wait_for(&|| slot.state.load(SeqCst) == KILLED, Duration::from_secs(1));
    }
    slot.verdict.store(VERDICT_RESUME, SeqCst);
    wait_for(&|| slot.state.load(SeqCst) != STOPPED, Duration::from_secs(1));
    false
}

pub struct EmbeddedEngine {
    engine: LeanRef,
    stack: usize,
    policy: KillPolicy,
    /// Give each check thread its own working directory (the request's `cwd`).
    thread_cwd: AtomicBool,
    /// The server's own `LEAN_*` variables that a request must agree with.
    env: Vec<(String, String)>,
    sysroot: std::path::PathBuf,
    registry: Registry,
    prober: Arc<Prober>,
    memory: Arc<Memory>,
    reaper: Arc<Reaper>,
    killed: AtomicU64,
    abandoned: AtomicU64,
    /// Checks answered "aborted" after a fatal fault on their thread.
    aborted: AtomicU64,
}

impl EmbeddedEngine {
    /// The runtime must have been started (`runtime::start`).
    pub fn new(store_dir: Option<&Path>) -> Result<Self, String> {
        let rt = runtime::get().ok_or("the Lean runtime has not been started")?;
        let store = store_dir.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let stack = rt.config.thread_stack + STACK_BUFFER;
        // Lean code runs here too (Engine.new), so do it on a Lean-sized stack.
        let engine = on_lean_thread(stack, move || unsafe {
            let mut err: *mut LeanObject = std::ptr::null_mut();
            let e = sys::lf_shim_engine_new(store.as_ptr(), store.len(), &mut err);
            if e.is_null() {
                Err(format!("Engine.new failed: {}", sys::take_string(err)))
            } else {
                Ok(LeanRef(e))
            }
        })??;
        record_text_ranges();
        install_kill_handler();
        install_fault_handler();
        let prober = Prober::start(engine.clone(), stack)?;
        let memory = Memory::start(engine.clone(), stack)?;
        Chores::start(stack)?;
        let reaper = Reaper::start(prober.clone())?;
        Ok(EmbeddedEngine {
            engine,
            stack,
            policy: KillPolicy::default(),
            thread_cwd: AtomicBool::new(true),
            env: fixed_env(std::env::vars()),
            sysroot: rt.config.sysroot.canonicalize().unwrap_or_else(|_| rt.config.sysroot.clone()),
            registry: Registry::new(),
            prober,
            memory,
            reaper,
            killed: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
            aborted: AtomicU64::new(0),
        })
    }

    pub fn with_policy(mut self, policy: KillPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// On by default: the check thread leaves the process's shared working directory and changes
    /// to the request's `cwd` (Linux `unshare(CLONE_FS)`, macOS `pthread_chdir_np`). Lean's pool
    /// threads keep the process's directory. Off, or when the call fails, a request whose `cwd`
    /// is not the process's own is declined.
    pub fn set_thread_cwd(&self, on: bool) {
        self.thread_cwd.store(on, SeqCst);
    }

    /// The main module name stock Lean derives for `file` started in `cwd`, in the form
    /// `CheckRequest::main_module` takes (`None`: `_stdin`).
    pub fn main_module_for(&self, file: &Path, cwd: &Path) -> Option<String> {
        let file = cwd.join(file).to_string_lossy().into_owned();
        let cwd = cwd.to_string_lossy().into_owned();
        let parts = on_lean_thread(self.stack, move || unsafe {
            sys::take_string(sys::lf_shim_main_module(file.as_ptr(), file.len(), cwd.as_ptr(), cwd.len()))
        })
        .ok()?;
        if parts.is_empty() {
            return None;
        }
        lf_core::engine::join_module_name(&parts.split('\0').collect::<Vec<_>>())
    }

    /// Why this request's environment cannot be honoured, if so. `LEAN_PATH` is passed down per
    /// check, `LEAN_NUM_THREADS` only sizes the shared pool, `LEAN_SYSROOT` must name our
    /// toolchain, and every other `LEAN_*` variable must have the value this process started with.
    fn env_conflict(&self, req: &CheckRequest) -> Option<String> {
        if let Some(root) = req.env_var("LEAN_SYSROOT") {
            let theirs = Path::new(root).canonicalize().unwrap_or_else(|_| root.into());
            if theirs != self.sysroot {
                return Some(format!("LEAN_SYSROOT is {root}"));
            }
        }
        let theirs = fixed_env(req.env.iter().cloned());
        if theirs != self.env {
            let name = theirs
                .iter()
                .find(|kv| !self.env.contains(kv))
                .or_else(|| self.env.iter().find(|kv| !theirs.contains(kv)))
                .map(|kv| kv.0.as_str())
                .unwrap_or("");
            return Some(format!("{name} differs from the server's environment"));
        }
        None
    }

    /// Check threads stopped by force since start. Each one leaked what it held.
    pub fn killed_threads(&self) -> u64 {
        self.killed.load(SeqCst) + self.reaper.parked_later.load(SeqCst)
    }

    /// Check threads given up on that still run or are blocked: not those the reaper has stopped
    /// since, nor those that ended by themselves, nor those inert now (the threads of the check use
    /// no processor: parked by the allocation hook, or waiting for such a one).
    pub fn abandoned_threads(&self) -> u64 {
        let r = &self.reaper;
        self.abandoned
            .load(SeqCst)
            .saturating_sub(r.parked_later.load(SeqCst) + r.ended_later.load(SeqCst) + r.inert.load(SeqCst))
    }

    /// Given-up checks that are inert now (see `abandoned_threads`).
    pub fn inert_threads(&self) -> u64 {
        self.reaper.inert.load(SeqCst)
    }

    /// True if the task manager and the engine's shared cells answer within `timeout`.
    /// For the watchdog: false means some thread sits on a process-wide lock.
    pub fn healthy(&self, timeout: Duration) -> bool {
        self.prober.probe(timeout)
    }

    pub fn check_with(&self, req: &CheckRequest, cancel: &CancelToken, policy: KillPolicy) -> Outcome {
        self.check_mode(req, cancel, policy, false)
    }

    /// `check_with`; `isolated` runs `Leanfast.Engine.checkIsolated`, which never declines: its answer
    /// is stock's, or a `fallback` whose stats carry "internal_error".
    pub fn check_mode(&self, req: &CheckRequest, cancel: &CancelToken, policy: KillPolicy, isolated: bool) -> Outcome {
        let slot = Arc::new(Slot {
            id: req.id,
            state: AtomicU32::new(RUNNING),
            verdict: AtomicU32::new(VERDICT_NONE),
            refused: AtomicU32::new(0),
            mode: policy.mode,
            careful: policy.careful,
            result: UnsafeCell::new(None),
            waiter: std::thread::current(),
            thread: UnsafeCell::new(unsafe { std::mem::zeroed() }),
            kill_requested: AtomicBool::new(false),
            cancel_at: AtomicU64::new(0),
            epoch: Instant::now(),
            jmp: UnsafeCell::new([0; JMP_WORDS]),
            fault: AtomicU32::new(0),
            fault_pc: AtomicUsize::new(0),
            refused_by: [const { AtomicU32::new(0) }; 7],
            refused_pc: AtomicUsize::new(0),
            stopped_pc: AtomicUsize::new(0),
        });
        // Lean's token: created here so the callback exists before the check starts.
        let tk = Tk::new();
        {
            let tk = tk.clone();
            let slot = slot.clone();
            // Runs on whichever thread calls `cancel()` (the server's scheduler, mostly): records the
            // time and hands the rest to the engine's cancel-token thread (`Tk`), which sets Lean's
            // token (a promise and an atomic flag) and then wakes the waiting caller. The grace before
            // a forced stop counts from `cancel_at`, so a busy token thread cannot delay that.
            // Lean's token first: the patched interpreter (reclaim7, interp-cancel) throws in a running
            // #eval once `lf_check_cancelled` says so, and the engine must then already see the token
            // set, so that the interrupted command's state is not kept as a finished one.
            cancel.on_cancel(move || {
                let _ = slot.cancel_at.compare_exchange(0, slot.now(), SeqCst, SeqCst);
                tk.set_then_wake(slot);
            });
        }

        let main_module = match req.main_module_components() {
            Some(parts) => parts.join("\0").into_bytes(),
            None => Vec::new(),
        };
        let decline = |why: &str| Outcome {
            response: CheckResponse::decline(why),
            killed: false,
            abandoned: false,
            cancel_latency: None,
            kill_latency: None,
            stop_attempts: 0,
            stop_refusals: 0,
            stop_resumes: 0,
        };
        if let Some(why) = self.env_conflict(req) {
            return decline(&why);
        }
        let own_cwd = req.cwd.is_empty() || std::env::current_dir().is_ok_and(|d| d == Path::new(&req.cwd));
        let cwd = match (own_cwd, self.thread_cwd.load(SeqCst)) {
            (true, _) => None,
            (false, true) => match CString::new(req.cwd.as_bytes()) {
                Ok(c) => Some(c),
                Err(_) => return decline("the working directory contains a NUL byte"),
            },
            (false, false) => return decline("the working directory is not the server's"),
        };
        let watch = Arc::new(Watch { id: req.id, tk: tk.clone(), bytes: AtomicU64::new(0) });
        let job = Box::into_raw(Box::new(Job {
            engine: self.engine.clone(),
            file_name: req.file_name.clone().into_bytes(),
            contents: req.contents.clone(),
            main_module,
            lean_path: req.env_var("LEAN_PATH").map(|s| s.as_bytes().to_vec()),
            options: req.options.join("\0").into_bytes(),
            cwd,
            tk,
            slot: slot.clone(),
            id: req.id,
            isolated,
        }));
        threadmem::begin_check(req.id);
        let thread = match spawn_raw(self.stack, check_thread_main, job as *mut c_void, slot.thread.get()) {
            Ok(t) => t,
            Err(e) => {
                drop(unsafe { Box::from_raw(job) });
                threadmem::end_check(req.id);
                return decline(&format!("cannot create a check thread: errno {e}"));
            }
        };
        let entry = self.registry.insert(&slot);
        lock(&self.memory.watched).push(watch.clone());
        self.memory.thread.unpark();

        let mut stop: Option<StopReport> = None;
        loop {
            match slot.state.load(SeqCst) {
                DONE | ABORTED => break,
                FAULTED => {
                    self.settle_fault(&slot);
                    continue;
                }
                _ => {}
            }
            let cancel_at = slot.cancel_at.load(SeqCst);
            let mut due = slot.kill_requested.load(SeqCst);
            if let (Some(grace), true) = (policy.grace, cancel_at != 0) {
                let deadline = slot.epoch + Duration::from_nanos(cancel_at) + grace;
                let now = Instant::now();
                if now >= deadline {
                    due = true;
                } else if !due {
                    std::thread::park_timeout(deadline - now);
                    continue;
                }
            }
            if due && policy.mode != KillMode::None {
                let report = self.stop(&slot, thread);
                log_stop(&slot, &report, "stop");
                stop = Some(report);
                break;
            }
            std::thread::park_timeout(Duration::from_millis(500));
        }
        // a fault while it was being stopped
        if slot.state.load(SeqCst) == FAULTED {
            self.settle_fault(&slot);
        }
        if let Some(i) = entry {
            self.registry.remove(i);
        }
        lock(&self.memory.watched).retain(|w| !Arc::ptr_eq(w, &watch));
        if !matches!(slot.state.load(SeqCst), DONE | ABORTED) {
            // The engine still counts the check as running and would keep the states it used.
            lock(&self.memory.given_up).push(watch.tk.clone());
            if crate::reclaim::enabled() {
                engine_log(&format!("check {}: given up; {}", req.id, crate::reclaim::tag_figures(req.id)));
                // before the scheduler can release the tag (allocstat::hold_release)
                lock(&self.memory.reclaims).push(crate::reclaim::Pending::new(req.id, &req.file_name));
            }
            self.memory.thread.unpark();
        }
        let end = slot.now();
        let cancel_at = slot.cancel_at.load(SeqCst);
        let cancel_latency = (cancel_at != 0).then(|| Duration::from_nanos(end.saturating_sub(cancel_at)));
        let state = slot.state.load(SeqCst);
        let thread_bytes = if state == KILLED || state == ABORTED {
            threadmem::forget(req.id);
            None
        } else {
            threadmem::end_check(req.id)
        };
        let gone = state == DONE || state == ABORTED || (state == KILLED && policy.mode != KillMode::Park);
        // Given up on, with a signal handler that can still stop it: the reaper goes on trying.
        let reap = !matches!(state, DONE | KILLED | ABORTED) && policy.mode == KillMode::Park;
        unsafe {
            if gone {
                libc::pthread_join(thread, std::ptr::null_mut());
            } else if !reap {
                libc::pthread_detach(thread);
            }
        }
        if reap {
            lock(&self.reaper.queue).push(slot.clone());
            self.reaper.thread.unpark();
        }
        // Returned after its cancel while threads of Lean's pool still work for it (tasks that ignored
        // the cancel; the host marks them to park at their next allocation, `orphans_of`): reclaimed as
        // a given-up check's is, once they have parked. Otherwise, when they go inert the host releases
        // the tag, after which a reclaim does nothing (E5), and what they built stays until a restart
        // (runtime docs/reclaim.md section 12; soak rc9b: 10.7 GB on lf-bench-3b, 18.8 GB on lf-bench-9).
        // Its result is safe: the check thread has ended, and the output was copied out of Lean's
        // objects into raw memory, which the reclaim does not touch (E3, rawseg).
        if state == DONE && cancel_at != 0 && crate::reclaim::enabled() {
            let count = || {
                let mut n = 0;
                threadmem::each_thread(|_, _, check| n += usize::from(check == req.id));
                n
            };
            // A task that saw the cancel (an `#eval` the interpreter interrupted) may still be
            // unwinding when the check thread returns: given up at once, it would park at the
            // allocation of its interrupt, a pool thread lost for good. It gets `ORPHAN_GRACE`.
            let waited = Instant::now();
            let mut orphans = count();
            while orphans > 0 && waited.elapsed() < ORPHAN_GRACE {
                std::thread::sleep(Duration::from_millis(2));
                orphans = count();
            }
            if orphans > 0 {
                threadmem::give_up(req.id);
                engine_log(&format!(
                    "check {}: returned after its cancel, but {orphans} thread(s) of Lean's pool still work for it: its memory is reclaimed once they have parked; {}",
                    req.id,
                    crate::reclaim::tag_figures(req.id)
                ));
                crate::reclaim::ORPHANS.fetch_add(1, SeqCst);
                lock(&self.memory.reclaims).push(crate::reclaim::Pending::new(req.id, &req.file_name));
                self.memory.thread.unpark();
            } else if let Some(left) = lf_core::allocstat::live_bytes(req.id).filter(|&b| b >= LEFT_AFTER_CANCEL) {
                // Ended by itself at its cancel, with nothing of it running, yet its tag still holds
                // memory: an evaluation the interpreter interrupted (reclaim7, interp-cancel) unwinds
                // through IR frames whose values are never released (local test: 400 MB of a stopped
                // `#eval` stayed live, for good). Taken back as a given-up check's is: the engine
                // forgets what it kept of the check, then the allocator reclaims the tag.
                engine_log(&format!(
                    "check {}: returned after its cancel, and its tag still holds {} MB with nothing of it running: reclaimed once the engine has let go of it",
                    req.id,
                    left >> 20
                ));
                crate::reclaim::LEFT_AFTER_CANCEL_RECLAIMS.fetch_add(1, SeqCst);
                lock(&self.memory.given_up).push(watch.tk.clone());
                lock(&self.memory.reclaims).push(crate::reclaim::Pending::new(req.id, &req.file_name));
                self.memory.thread.unpark();
            }
        }
        let (kill_latency, stop_attempts, stop_refusals, stop_resumes) =
            stop.as_ref().map(|s| (Some(s.took), s.attempts, s.refusals, s.resumes)).unwrap_or((None, 0, 0, 0));
        match state {
            DONE => {
                let mut response = unsafe { (*slot.result.get()).take() }.expect("check thread left no result");
                if let (Some(b), Some(rest)) = (thread_bytes, response.stats_json.strip_prefix('{')) {
                    let sep = if rest.trim_start().starts_with('}') { "" } else { "," };
                    response.stats_json = format!("{{\"threadMemBytes\":{b}{sep}{rest}");
                }
                Outcome { response, killed: false, abandoned: false, cancel_latency, kill_latency, stop_attempts, stop_refusals, stop_resumes }
            }
            ABORTED => {
                self.aborted.fetch_add(1, SeqCst);
                let what = if slot.fault.load(SeqCst) == FAULT_STACK { "stack overflow" } else { "abort" };
                let at = code_name(slot.fault_pc.load(SeqCst));
                Outcome {
                    response: CheckResponse {
                        stdout: Vec::new(),
                        exit_code: -libc::SIGABRT,
                        stats_json: format!("{{\"aborted\":{},\"abortedAt\":{}}}", lf_core::json::quote(what), lf_core::json::quote(&at)),
                        fallback: false,
                    },
                    killed: false,
                    abandoned: false,
                    cancel_latency,
                    kill_latency,
                    stop_attempts,
                    stop_refusals,
                    stop_resumes,
                }
            }
            KILLED => {
                self.killed.fetch_add(1, SeqCst);
                Outcome {
                    response: CheckResponse::decline("check thread stopped by force"),
                    killed: true,
                    abandoned: false,
                    cancel_latency,
                    kill_latency,
                    stop_attempts,
                    stop_refusals,
                    stop_resumes,
                }
            }
            _ => {
                self.abandoned.fetch_add(1, SeqCst);
                Outcome {
                    response: CheckResponse::decline("check thread could not be stopped safely; abandoned"),
                    killed: false,
                    abandoned: true,
                    cancel_latency,
                    kill_latency,
                    stop_attempts,
                    stop_refusals,
                    stop_resumes,
                }
            }
        }
    }

    /// A check thread that hit a fatal fault waits, stopped: it escapes when the process answers the
    /// probe (as for a kill), else it ends the process.
    fn settle_fault(&self, slot: &Slot) {
        // unlike a kill, a fault cannot be tried again later: the probe gets a longer budget
        let t0 = Instant::now();
        let mut ok = !slot.careful;
        while !ok && t0.elapsed() < FAULT_PROBE_BUDGET {
            ok = self.prober.probe(PROBE_BUDGET);
        }
        slot.verdict.store(if ok { VERDICT_STAY } else { VERDICT_RESUME }, SeqCst);
        let end = Instant::now() + Duration::from_secs(1);
        while slot.state.load(SeqCst) == FAULTED && Instant::now() < end {
            std::thread::sleep(Duration::from_micros(50));
        }
    }

    /// Second rung of the ladder. Returns with the slot in `DONE` (the check finished by
    /// itself), `KILLED` (the thread is stopped for good), or still `RUNNING` (given up).
    fn stop(&self, slot: &Slot, thread: libc::pthread_t) -> StopReport {
        let t0 = Instant::now();
        let mut attempts = 0u32;
        let wait_for = |pred: &dyn Fn() -> bool, limit: Duration| {
            let end = Instant::now() + limit;
            while !pred() && Instant::now() < end {
                std::thread::sleep(Duration::from_micros(50));
            }
            pred()
        };
        if matches!(slot.mode, KillMode::Exit | KillMode::Cancel) {
            unsafe {
                if slot.mode == KillMode::Cancel {
                    libc::pthread_cancel(thread);
                } else {
                    libc::pthread_kill(thread, KILL_SIGNAL);
                }
            }
            wait_for(&|| slot.state.load(SeqCst) != RUNNING, Duration::from_secs(5));
            return StopReport { took: t0.elapsed(), attempts: 1, refusals: 0, resumes: 0, releasing_waits: 0 };
        }
        let mut resumed = 0u32;
        let mut hold_rounds = test_stop_hold();
        let mut budget_from = t0;
        // a thread giving memory back in the allocator's free loop refuses every signal until it is
        // done: it is waited for, with a growing pause, not signalled every millisecond
        let mut releasing = Releasing::default();
        while budget_from.elapsed() < STOP_BUDGET + releasing.waited || hold_rounds > 0 {
            if matches!(slot.state.load(SeqCst), DONE | FAULTED | ABORTED) {
                break;
            }
            attempts += 1;
            let refused_before = slot.refused.load(SeqCst);
            slot.verdict.store(VERDICT_NONE, SeqCst);
            unsafe { libc::pthread_kill(thread, KILL_SIGNAL) };
            wait_for(
                &|| slot.state.load(SeqCst) != RUNNING || slot.refused.load(SeqCst) != refused_before,
                Duration::from_millis(50),
            );
            if slot.state.load(SeqCst) != STOPPED {
                // refused (inside libc, or at a place lf_shim_stop_unsafe names) or finished meanwhile
                let refused = slot.refused.load(SeqCst) != refused_before;
                let pause = if refused { releasing.pause(slot.refused_pc.load(SeqCst)).or_else(|| Some(releasing.refused())) } else { None };
                std::thread::sleep(pause.unwrap_or(STOP_RETRY));
                continue;
            }
            releasing.left();
            if slot.careful && hold_rounds > 0 {
                // LEANFAST_TEST_STOP_HOLD: held stopped until the test releases it, then resumed
                hold_rounds -= 1;
                let round = TEST_HELD_ROUNDS.fetch_add(1, SeqCst) + 1;
                TEST_HELD.store(round, SeqCst);
                wait_for(&|| TEST_RELEASED.load(SeqCst) >= round, Duration::from_secs(60));
                TEST_HELD.store(0, SeqCst);
                resumed += 1;
                slot.verdict.store(VERDICT_RESUME, SeqCst);
                wait_for(&|| slot.state.load(SeqCst) != STOPPED, Duration::from_secs(1));
                budget_from = Instant::now();
                // LEANFAST_TEST_STOP_HOLD_GAP_MS=G: the next stop comes after a random 0..G ms of running
                let gap = test_stop_hold_gap_ms();
                if gap > 0 {
                    std::thread::sleep(Duration::from_millis(test_random() % gap));
                }
                continue;
            }
            if !slot.careful || self.prober.probe(PROBE_BUDGET) {
                slot.verdict.store(VERDICT_STAY, SeqCst);
                wait_for(&|| slot.state.load(SeqCst) == KILLED, Duration::from_secs(1));
                break;
            }
            // Something process-wide is held: let the thread run on and try again.
            resumed += 1;
            slot.verdict.store(VERDICT_RESUME, SeqCst);
            wait_for(&|| slot.state.load(SeqCst) != STOPPED, Duration::from_secs(1));
            std::thread::sleep(STOP_RETRY);
        }
        StopReport { took: t0.elapsed(), attempts, refusals: slot.refused.load(SeqCst), resumes: resumed, releasing_waits: releasing.waits }
    }
}

/// The wait for a check thread in the allocator's free loop (`lr_free`, `free_loop`), where a stop is
/// always refused (it holds the allocator's state) and which ends by itself: instead of a signal
/// every `STOP_RETRY` (the rc6 soak: 457 refusals in 500 ms), a pause that doubles from
/// `RELEASE_PAUSE_MIN` to `RELEASE_PAUSE_MAX`, for at most `RELEASE_WAIT` in all, added to the
/// stop's budget.
#[derive(Default)]
struct Releasing {
    pause: Duration,
    waited: Duration,
    waits: u32,
    /// The pause after a refusal elsewhere (inside libc: a futex, a syscall), within the budget.
    refused_pause: Duration,
}

/// After a stop refused outside the free loop (the rc7 soak: 409 signals in 500 ms at a futex wait):
/// a pause that doubles from `RELEASE_PAUSE_MIN` to this, within the stop's budget (some 35 signals).
const REFUSED_PAUSE_MAX: Duration = Duration::from_millis(16);

const RELEASE_PAUSE_MIN: Duration = Duration::from_millis(1);
const RELEASE_PAUSE_MAX: Duration = Duration::from_millis(50);
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// Whether a code location (`lf_core::sym::name`) is the allocator's free loop.
fn in_free_loop(name: &str) -> bool {
    name.contains("free_loop") || name.contains("lr_free")
}

impl Releasing {
    /// The pause before the next signal after one refused at `pc`: `None` unless `pc` is in the free
    /// loop and the wait has time left.
    fn pause(&mut self, pc: usize) -> Option<Duration> {
        if pc == 0 || !in_free_loop(&code_name(pc)) {
            return None;
        }
        self.next()
    }

    fn next(&mut self) -> Option<Duration> {
        if self.waited >= RELEASE_WAIT {
            return None;
        }
        self.pause = (self.pause * 2).clamp(RELEASE_PAUSE_MIN, RELEASE_PAUSE_MAX).min(RELEASE_WAIT - self.waited);
        self.waited += self.pause;
        self.waits += 1;
        Some(self.pause)
    }

    /// The pause after a stop refused outside the free loop.
    fn refused(&mut self) -> Duration {
        self.refused_pause = (self.refused_pause * 2).clamp(RELEASE_PAUSE_MIN, REFUSED_PAUSE_MAX);
        self.refused_pause
    }

    /// Stopped outside the free loop: a later wait starts short again.
    fn left(&mut self) {
        self.pause = Duration::ZERO;
        self.refused_pause = Duration::ZERO;
    }
}

struct StopReport {
    took: Duration,
    attempts: u32,
    refusals: u32,
    resumes: u32,
    /// Pauses for a thread in the allocator's free loop (`Releasing`).
    releasing_waits: u32,
}

/// Names of the refusal reasons, by index of `Slot::refused_by`.
const REFUSAL_NAMES: [&str; 7] =
    ["not careful", "deferred", "reference window", "task-manager lock", "outside lean_text", "counted lock", "outside Lean's code"];

/// One log line for a stop of check `slot.id` (`what`: the first `stop`, or the reaper's): how it
/// ended, the signals sent, the refusals by reason, and where the latest refused signal found it.
fn log_stop(slot: &Slot, r: &StopReport, what: &str) {
    let state = match slot.state.load(SeqCst) {
        DONE => "it finished by itself",
        KILLED => "stopped",
        ABORTED | FAULTED => "it faulted",
        _ => "not stopped: given up, the reaper tries on",
    };
    let by: Vec<String> = (0..7)
        .filter_map(|i| {
            let n = slot.refused_by[i].load(SeqCst);
            (n > 0).then(|| format!("{} {n}", REFUSAL_NAMES[i]))
        })
        .collect();
    let pc = slot.refused_pc.load(SeqCst);
    let mut at = if pc == 0 { String::new() } else { format!("; last refused at {}", code_name(pc)) };
    let stopped = slot.stopped_pc.load(SeqCst);
    if stopped != 0 && slot.state.load(SeqCst) == KILLED {
        at += &format!("; stopped at {}", code_name(stopped));
    }
    if r.releasing_waits > 0 {
        at += &format!("; waited {} time(s) for it to leave the allocator's free loop", r.releasing_waits);
    }
    engine_log(&format!(
        "check {}: {what}: {state} after {} signal(s) in {} ms, {} resumed; refused {}{at}",
        slot.id,
        r.attempts,
        r.took.as_millis(),
        r.resumes,
        if by.is_empty() { "none".to_string() } else { by.join(", ") }
    ));
}

/// A line in the server's log (stderr), in its format.
pub(crate) fn engine_log(msg: &str) {
    lf_core::platform::write_stderr(&format!(
        "{} leanfastd: engine: {msg}\n",
        lf_core::platform::rfc3339(lf_core::platform::now_ms())
    ));
}

/// How long `stop` keeps looking for a safe place before the check is abandoned.
const STOP_BUDGET: Duration = Duration::from_millis(500);

/// Tests only: `LEANFAST_TEST_STOP_HOLD=N` makes each careful stop hold the thread stopped N times
/// (`test_stop_held` names the round; `test_stop_release` lets it run on) before it stops for good,
/// with no time budget meanwhile. A test checks what other threads can still do while it is held.
fn test_stop_hold() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("LEANFAST_TEST_STOP_HOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
}
fn test_stop_hold_gap_ms() -> u64 {
    static G: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *G.get_or_init(|| std::env::var("LEANFAST_TEST_STOP_HOLD_GAP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
}
/// xorshift64, seeded from the clock once: test timing only.
fn test_random() -> u64 {
    static X: AtomicU64 = AtomicU64::new(0);
    let mut x = X.load(SeqCst);
    if x == 0 {
        x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    X.store(x, SeqCst);
    x
}
static TEST_HELD_ROUNDS: AtomicU64 = AtomicU64::new(0);
static TEST_HELD: AtomicU64 = AtomicU64::new(0);
static TEST_RELEASED: AtomicU64 = AtomicU64::new(0);

/// Tests: the round a stopped thread is held in now (0: none).
pub fn test_stop_held() -> u64 {
    TEST_HELD.load(SeqCst)
}

/// Tests: lets the thread held in `round` run on.
pub fn test_stop_release(round: u64) {
    TEST_RELEASED.fetch_max(round, SeqCst);
}

/// Where stop signals landed, for tests: the last 4096 (pc, reason; 0 = taken), lock-free.
const PC_LOG: usize = 4096;
static PC_LOG_PC: [AtomicUsize; PC_LOG] = [const { AtomicUsize::new(0) }; PC_LOG];
static PC_LOG_WHY: [AtomicUsize; PC_LOG] = [const { AtomicUsize::new(0) }; PC_LOG];
static PC_LOG_N: AtomicUsize = AtomicUsize::new(0);
fn test_record_pc(pc: usize, why: usize) {
    let i = PC_LOG_N.fetch_add(1, SeqCst) % PC_LOG;
    PC_LOG_PC[i].store(pc, SeqCst);
    PC_LOG_WHY[i].store(why, SeqCst);
}
/// Tests: (pc, reason) of the stop signals a careful stop sent (reason 0: the stop was taken;
/// 6: outside the code ranges), oldest first, at most the last 4096.
pub fn stop_signal_pcs() -> Vec<(usize, usize)> {
    let n = PC_LOG_N.load(SeqCst);
    (n.saturating_sub(PC_LOG)..n).map(|i| (PC_LOG_PC[i % PC_LOG].load(SeqCst), PC_LOG_WHY[i % PC_LOG].load(SeqCst))).collect()
}

/// Refused stop signals by reason since the start: [outside the engine's code ranges or the
/// killable window, 1 defer count, 2 reference window, 3 task-manager lock, 4 outside lean_text,
/// 5 a counted lock (static link)].
static REFUSED_WHY: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub fn stop_refusals_by_reason() -> [u64; 6] {
    std::array::from_fn(|i| REFUSED_WHY[i].load(SeqCst))
}
const STOP_RETRY: Duration = Duration::from_millis(1);
const PROBE_BUDGET: Duration = Duration::from_millis(25);
/// How long a check thread that hit a fatal fault waits for the probe before the process ends.
const FAULT_PROBE_BUDGET: Duration = Duration::from_secs(2);

impl Engine for EmbeddedEngine {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.check_with(req, cancel, self.policy).response
    }

    fn check_isolated(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.check_mode(req, cancel, self.policy, true).response
    }

    /// Asks for the thread of check `id` to be stopped (see `KillMode`); the pending `check`
    /// call does the stopping and returns a decline within about half a second. Does not block.
    fn kill(&self, id: u64) {
        self.registry.kill(id);
    }

    /// The engine's estimate (`Leanfast.Engine.checkMemory`), at most `SAMPLE_EVERY` old: the
    /// states the check has added plus what the process has grown by since the oldest of its
    /// commands that still runs was started. 0 while it loads its imports.
    fn check_memory(&self, id: u64) -> Option<u64> {
        lock(&self.memory.watched).iter().find(|w| w.id == id).map(|w| w.bytes.load(SeqCst))
    }

    /// The engine lets go of every kept state no running check uses and gives the freed memory
    /// back to the system, on threads of its own.
    fn release_memory(&self) {
        self.memory.releasing.store(true, SeqCst);
        self.memory.release.store(true, SeqCst);
        self.memory.thread.unpark();
    }

    fn releasing(&self) -> bool {
        self.memory.releasing.load(SeqCst)
    }

    fn status_json(&self) -> Option<String> {
        let m = &self.memory;
        let r = &self.reaper;
        // The engine's own figures (`Leanfast.Engine.status`), then ours.
        let engine = lock(&m.engine_status).clone();
        let engine = engine.trim().strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or("");
        Some(format!(
            "{{{}{}{}{}\"releases\":{},\"states_released_bytes\":{},\"threads_stopped\":{},\"threads_given_up\":{},\"threads_stopped_later\":{},\"threads_ended_later\":{},\"threads_inert\":{},\"threads_went_inert\":{},\"stop_refusals_by_reason\":{:?},\"lean_alloc_parked_threads\":{},\"gmp_park_check\":{},\"mi_purge_delay_ms\":{},\"lr_alloc_give_back\":{},\"lr_alloc_purges\":{},\"lr_alloc_purged_bytes\":{},\"lr_alloc_trims\":{},\"lr_alloc_trimmed_bytes\":{},\"tag_reclaim\":{}}}",
            engine,
            if engine.is_empty() { "" } else { "," },
            crate::rtstats::json().map(|j| format!("\"runtime_tasks\":{j},")).unwrap_or_default(),
            chores().map(|c| format!("\"cancel_tokens\":{},", c.json())).unwrap_or_default(),
            m.releases.load(SeqCst),
            m.released_bytes.load(SeqCst),
            self.killed.load(SeqCst),
            self.abandoned.load(SeqCst),
            r.parked_later.load(SeqCst),
            r.ended_later.load(SeqCst),
            r.inert.load(SeqCst),
            r.went_inert.load(SeqCst),
            stop_refusals_by_reason(),
            threadmem::parked_threads(),
            crate::threadmem::gmp_hooked(),
            crate::threadmem::purge_delay_ms().map_or("null".to_string(), |v| v.to_string()),
            lf_core::allocstat::give_back().is_some(),
            m.purges.load(SeqCst),
            m.purged_bytes.load(SeqCst),
            m.trims.load(SeqCst),
            m.trimmed_bytes.load(SeqCst),
            crate::reclaim::json()
        ))
    }
}

/// Marks the slot `KILLED` if the frame is left by unwinding (modes `Exit` and `Cancel`).
struct UnwindMark(*const Slot);

impl Drop for UnwindMark {
    fn drop(&mut self) {
        let slot = unsafe { &*self.0 };
        let _ = slot.state.compare_exchange(RUNNING, KILLED, SeqCst, SeqCst);
    }
}

unsafe extern "C-unwind" fn check_thread_main(arg: *mut c_void) -> *mut c_void {
    let job = Box::from_raw(arg as *mut Job);
    let slot: *const Slot = Arc::as_ptr(&job.slot);
    if job.cwd.as_ref().is_some_and(|cwd| !enter_private_cwd(cwd)) {
        *(*slot).result.get() = Some(CheckResponse::decline("cannot give the check thread its own working directory"));
        (*slot).state.store(DONE, SeqCst);
        job.slot.waiter.unpark();
        return std::ptr::null_mut();
    }
    // The rest of the mask is inherited from the caller; a host that blocks signals in its
    // threads must not thereby make this thread unstoppable.
    let mut stop_signal: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut stop_signal);
    libc::sigaddset(&mut stop_signal, KILL_SIGNAL);
    libc::pthread_sigmask(libc::SIG_UNBLOCK, &stop_signal, std::ptr::null_mut());
    let alt = enter_fault_stack();
    sys::lf_shim_thread_enter();
    crate::threadmem::work_for(job.id);
    if (*slot).mode == KillMode::Cancel {
        let mut old = 0;
        pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, &mut old);
    }
    let mark = UnwindMark(slot);
    let escaped = sys::lf_shim_run_guarded(
        (*slot).jmp.get() as *mut c_void,
        check_body,
        &*job as *const Job as *mut c_void,
    );
    std::mem::forget(mark);
    if escaped != 0 {
        // Mode `Escape`, or a fatal fault: the frames of the check are gone and nothing of it was
        // released. Releasing the job's Lean objects would run the allocator on this thread's heap.
        leave_fault_stack(alt);
        if (*slot).fault.load(SeqCst) != 0 {
            (*slot).state.store(ABORTED, SeqCst);
            (*slot).waiter.unpark();
        } else {
            (*slot).state.store(KILLED, SeqCst);
        }
        std::mem::forget(job);
        return std::ptr::null_mut();
    }
    leave_fault_stack(alt);
    // What the check freed, and what other threads freed of its allocations, sits in this thread's
    // allocator heap; the thread's end would hand most of it to other threads, not to the system.
    sys::lf_shim_collect_thread();
    sys::lf_shim_thread_exit();
    crate::threadmem::work_for(0);
    (*slot).state.store(DONE, SeqCst);
    job.slot.waiter.unpark();
    std::ptr::null_mut()
}

unsafe fn shim_check(job: &Job, extra_flags: u8) -> sys::ShimResult {
    let mut res = sys::ShimResult { out: std::ptr::null_mut(), stats: std::ptr::null_mut(), code: 0, fallback: 0 };
    let (path, flags): (&[u8], u8) = match &job.lean_path {
        Some(p) => (p, sys::CHECK_HAS_LEAN_PATH),
        None => (&[], 0),
    };
    sys::lf_shim_check(
        job.engine.ptr(),
        job.file_name.as_ptr(),
        job.file_name.len(),
        job.contents.as_ptr(),
        job.contents.len(),
        job.main_module.as_ptr(),
        job.main_module.len(),
        path.as_ptr(),
        path.len(),
        job.options.as_ptr(),
        job.options.len(),
        flags | extra_flags,
        job.tk.ptr(),
        &mut res,
    );
    res
}

/// Everything between `KILLABLE.set(slot)` and `KILLABLE.set(null)` may be abandoned mid-way, so
/// it must not own Rust values or call into the Rust allocator.
///
/// The engine imports inside `check`, and a thread must not be stopped by force inside an import.
/// So the header is checked by itself first, unkillable, which loads the imports into the engine's
/// header cache (or waits for another check that is loading the same header); the real check then
/// finds them there and can be stopped. A header that produced any output is not cached by the
/// engine, so that check imports again and stays unkillable to its end.
unsafe extern "C-unwind" fn check_body(arg: *mut c_void) {
    let job = &*(arg as *const Job);
    // a panic must not unwind into the C frames of `lf_shim_run_guarded`: that aborts the process
    if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_body_inner(job))) {
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".to_string());
        *job.slot.result.get() = Some(CheckResponse::decline(&format!("panic on the check thread: {msg}")));
    }
}

unsafe fn check_body_inner(job: &Job) {
    if job.isolated {
        let res = shim_check(job, sys::CHECK_ISOLATED);
        *job.slot.result.get() = Some(CheckResponse {
            stdout: sys::take_bytes(res.out),
            exit_code: res.code as i32,
            stats_json: sys::take_string(res.stats),
            fallback: res.fallback != 0,
        });
        return;
    }
    let entry = header_pass_begin();
    // not given up while here (`lf_core::threadmem::in_header_pass`)
    let mine = threadmem::header_pass_begin(job.id);
    let header_from = mono_ns();
    // What an import touches (mapped module files above all) is shared, not this check's.
    crate::threadmem::work_for(0);
    HEADER_ASKER.with(|h| h.set(job.id));
    let header = shim_check(job, sys::CHECK_HEADER_ONLY);
    HEADER_ASKER.with(|h| h.set(0));
    crate::threadmem::work_for(job.id);
    let header_ms = mono_ns().saturating_sub(header_from) / 1_000_000;
    if let Some(i) = entry {
        HEADER_PASSES[i].store(0, SeqCst);
    }
    threadmem::header_pass_end(mine);
    let mut out_len = 0usize;
    sys::lf_shim_bytes(header.out, &mut out_len);
    let loaded = header.fallback == 0 && header.code == 0 && out_len == 0;
    sys::lf_shim_dec(header.out);
    if header.fallback != 0 && sys::lf_shim_cancel_is_set(job.tk.ptr()) != 0 {
        // for example "cancelled while waiting for an import"
        *job.slot.result.get() = Some(CheckResponse {
            stdout: Vec::new(),
            exit_code: 0,
            stats_json: sys::take_string(header.stats),
            fallback: true,
        });
        return;
    }
    if loaded {
        KILLABLE.with(|k| k.set(Arc::as_ptr(&job.slot)));
    }
    if test_stall(&job.contents) {
        sys::lf_shim_test_stall();
    }
    let res = shim_check(job, 0);
    KILLABLE.with(|k| k.set(std::ptr::null()));
    let stats = sys::lf_shim_merge_stats(res.stats, header.stats, header_ms, 0);
    let response = CheckResponse {
        stdout: sys::take_bytes(res.out),
        exit_code: res.code as i32,
        stats_json: sys::take_string(stats),
        fallback: res.fallback != 0,
    };
    *job.slot.result.get() = Some(response);
}

/// Tests only: with `LEANFAST_TEST_STALL=TEXT` in the server's environment, a check whose file
/// contains TEXT waits for a promise that is never resolved, after its header (the server's stall
/// detector, `stall_s`, is what ends it). Read once.
fn test_stall(contents: &[u8]) -> bool {
    static MARK: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    let mark = MARK.get_or_init(|| std::env::var_os("LEANFAST_TEST_STALL").map(|v| v.into_encoded_bytes()).filter(|v| !v.is_empty()));
    mark.as_ref().is_some_and(|m| contents.windows(m.len()).any(|w| w == m.as_slice()))
}

/// `LEAN_*` variables whose value a check cannot choose for itself, sorted.
fn fixed_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut v: Vec<_> = vars
        .filter(|(k, _)| k.starts_with("LEAN_") && !matches!(k.as_str(), "LEAN_PATH" | "LEAN_SYSROOT" | "LEAN_NUM_THREADS"))
        .collect();
    v.sort();
    v
}

#[cfg(target_os = "linux")]
unsafe fn enter_private_cwd(cwd: &CString) -> bool {
    // CLONE_FS: stop sharing root, cwd and umask with the other threads of the process.
    libc::unshare(libc::CLONE_FS) == 0 && libc::chdir(cwd.as_ptr()) == 0
}

#[cfg(target_os = "macos")]
unsafe fn enter_private_cwd(cwd: &CString) -> bool {
    extern "C" {
        // libsystem_kernel; not in the SDK headers. Untested (see NOTES.md).
        fn pthread_chdir_np(path: *const std::os::raw::c_char) -> c_int;
    }
    pthread_chdir_np(cwd.as_ptr()) == 0
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
unsafe fn enter_private_cwd(_cwd: &CString) -> bool {
    false
}

extern "C" {
    fn pthread_setcanceltype(kind: c_int, old: *mut c_int) -> c_int;
}
/// Linux: 1. macOS: 0 (and there `PTHREAD_CANCEL_DEFERRED` is 2).
#[cfg(target_os = "linux")]
const PTHREAD_CANCEL_ASYNCHRONOUS: c_int = 1;
#[cfg(not(target_os = "linux"))]
const PTHREAD_CANCEL_ASYNCHRONOUS: c_int = 0;

/// SIGUSR2: free on both Linux and macOS, and Lean installs no handler for it.
pub const KILL_SIGNAL: c_int = libc::SIGUSR2;

fn install_kill_handler() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_kill_signal as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(KILL_SIGNAL, &sa, std::ptr::null_mut());
    });
}

/// Stack guard of a check thread: larger than glibc's one page, since a Lean frame can be larger.
const FAULT_GUARD: usize = 1 << 20;
/// Alternate signal stack of a check thread, for `on_fault` on an overflowed stack.
const FAULT_STACK_BYTES: usize = 64 << 10;

/// Gives this check thread an alternate signal stack and notes its stack guard. Returns the stack
/// for `leave_fault_stack`, or null.
unsafe fn enter_fault_stack() -> *mut c_void {
    #[cfg(target_os = "linux")]
    {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0 {
            let (mut addr, mut size, mut guard) = (std::ptr::null_mut(), 0usize, 0usize);
            libc::pthread_attr_getstack(&attr, &mut addr, &mut size);
            libc::pthread_attr_getguardsize(&attr, &mut guard);
            libc::pthread_attr_destroy(&mut attr);
            let low = addr as usize;
            if low != 0 && guard != 0 {
                GUARD.with(|g| g.set((low.saturating_sub(guard), low)));
            }
        }
    }
    let p = libc::mmap(
        std::ptr::null_mut(),
        FAULT_STACK_BYTES,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
    );
    if p == libc::MAP_FAILED {
        return std::ptr::null_mut();
    }
    let ss = libc::stack_t { ss_sp: p, ss_flags: 0, ss_size: FAULT_STACK_BYTES };
    if libc::sigaltstack(&ss, std::ptr::null_mut()) != 0 {
        libc::munmap(p, FAULT_STACK_BYTES);
        return std::ptr::null_mut();
    }
    p
}

unsafe fn leave_fault_stack(p: *mut c_void) {
    GUARD.with(|g| g.set((0, 0)));
    if p.is_null() {
        return;
    }
    let ss = libc::stack_t { ss_sp: std::ptr::null_mut(), ss_flags: libc::SS_DISABLE, ss_size: 0 };
    libc::sigaltstack(&ss, std::ptr::null_mut());
    libc::munmap(p, FAULT_STACK_BYTES);
}

/// The SIGSEGV and SIGBUS actions before ours (Rust's own, or the default): what `on_fault` hands
/// every fault that is not a check thread's stack overflow.
static mut PREV_FAULT: [std::mem::MaybeUninit<libc::sigaction>; 2] = [std::mem::MaybeUninit::zeroed(); 2];

fn install_fault_handler() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        for (i, sig) in [libc::SIGSEGV, libc::SIGBUS].into_iter().enumerate() {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_fault as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            // the profiler's SIGPROF and the kill signal wait until the fault is dealt with
            libc::sigfillset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, (*std::ptr::addr_of_mut!(PREV_FAULT))[i].as_mut_ptr());
        }
    });
}

/// A stack overflow on a check thread, in its killable window: that check's answer (`fatal`).
/// Anything else goes to the action before ours.
extern "C" fn on_fault(sig: c_int, info: *mut libc::siginfo_t, ctx: *mut c_void) {
    unsafe {
        let addr = (*info).si_addr() as usize;
        let (low, high) = GUARD.with(|g| g.get());
        if low != 0 && addr >= low && addr < high {
            fatal(FAULT_STACK, interrupted_pc(ctx));
            // not this check's alone: what stock does
            let msg = b"\nStack overflow detected. Aborting.\n";
            libc::write(2, msg.as_ptr() as *const c_void, msg.len());
            lf_shim_real_abort();
        }
        let prev = &*(*std::ptr::addr_of!(PREV_FAULT))[if sig == libc::SIGBUS { 1 } else { 0 }].as_ptr();
        let h = prev.sa_sigaction;
        if h == libc::SIG_IGN {
            return;
        }
        if h == libc::SIG_DFL {
            // the fault happens again on return, and kills
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigaction(sig, &dfl, std::ptr::null_mut());
            return;
        }
        if prev.sa_flags & libc::SA_SIGINFO != 0 {
            let f: extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) = std::mem::transmute(h);
            f(sig, info, ctx);
        } else {
            let f: extern "C" fn(c_int) = std::mem::transmute(h);
            f(sig);
        }
    }
}

extern "C" {
    fn lf_shim_real_abort() -> !;
}

/// A fatal fault on this thread (`FAULT_*`, at `pc`). On a check thread inside its killable window,
/// at a place in Lean's code (the careful rule of a kill), the thread stops and waits for the
/// thread waiting for its answer: when the process answers its probe the check escapes and is
/// answered "aborted" (`ABORTED`); otherwise this returns, and so it does on any other thread: the
/// caller then ends the process. Called from `on_fault` and from the shim's `abort`.
unsafe fn fatal(kind: u32, pc: usize) {
    let say = |m: &[u8]| {
        libc::write(2, m.as_ptr() as *const c_void, m.len());
    };
    let slot = KILLABLE.with(|k| k.get());
    if slot.is_null() {
        if GUARD.with(|g| g.get()).0 != 0 {
            say(b"leanfast: fatal fault on a check thread outside its killable window (the header): the process ends\n");
        }
        return;
    }
    let slot = &*slot;
    if slot.careful && !in_lean_code(pc) {
        say(b"leanfast: fatal fault on a check thread outside Lean's code: the process ends\n");
        return;
    }
    let mut all: libc::sigset_t = std::mem::zeroed();
    libc::sigfillset(&mut all);
    libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
    slot.fault_pc.store(pc, SeqCst);
    slot.fault.store(kind, SeqCst);
    slot.verdict.store(VERDICT_NONE, SeqCst);
    if slot.state.compare_exchange(RUNNING, FAULTED, SeqCst, SeqCst).is_err() {
        say(b"leanfast: fatal fault on a check thread that was being stopped: the process ends\n");
        return;
    }
    slot.waiter.unpark();
    let pause = libc::timespec { tv_sec: 0, tv_nsec: 20_000 };
    loop {
        match slot.verdict.load(SeqCst) {
            VERDICT_STAY => sys::lf_shim_escape(slot.jmp.get() as *mut c_void),
            VERDICT_RESUME => {
                say(b"leanfast: fatal fault on a check thread, and the process did not answer the probe: it ends\n");
                return;
            }
            _ => {
                libc::nanosleep(&pause, std::ptr::null_mut());
            }
        }
    }
}

/// The shim's `abort`: `pc` is its caller (libc++abi's `__abort_message` when a C++ exception is not
/// caught, as the interpreter's "deep recursion" one is; Lean's own `segv_handler`; Rust's abort).
/// Returns when the process must end.
#[no_mangle]
pub unsafe extern "C" fn lf_embed_fatal(pc: usize) {
    fatal(FAULT_ABORT, pc);
}

/// `function+offset` of a code address (the program's own symbol table, which `dladdr` does not
/// see in a static link; `dladdr` for a shared object), for the log. Not for a signal handler.
fn code_name(pc: usize) -> String {
    lf_core::sym::name(pc as u64)
}

/// Executable address ranges of the main program and of libleanshared: the code a check thread
/// runs when it is computing. Everything else (libc, the loader) may be inside a lock.
const MAX_RANGES: usize = 16;
static RANGES: [[AtomicUsize; 2]; MAX_RANGES] =
    [const { [AtomicUsize::new(0), AtomicUsize::new(0)] }; MAX_RANGES];
static RANGE_COUNT: AtomicUsize = AtomicUsize::new(0);

fn add_range(start: usize, len: usize) {
    let i = RANGE_COUNT.load(SeqCst);
    if i < MAX_RANGES && len != 0 {
        RANGES[i][0].store(start, SeqCst);
        RANGES[i][1].store(start + len, SeqCst);
        RANGE_COUNT.store(i + 1, SeqCst);
    }
}

fn in_lean_code(pc: usize) -> bool {
    let n = RANGE_COUNT.load(SeqCst);
    // No ranges known (unsupported platform): never claim a place is safe.
    (0..n).any(|i| pc >= RANGES[i][0].load(SeqCst) && pc < RANGES[i][1].load(SeqCst))
}

#[cfg(target_os = "linux")]
fn record_text_ranges() {
    unsafe extern "C" fn each(info: *mut libc::dl_phdr_info, _: usize, _: *mut c_void) -> c_int {
        let info = &*info;
        let name = if info.dlpi_name.is_null() { &[][..] } else { std::ffi::CStr::from_ptr(info.dlpi_name).to_bytes() };
        let wanted = name.is_empty() || name.windows(13).any(|w| w == b"libleanshared");
        if wanted {
            for i in 0..info.dlpi_phnum as usize {
                let ph = &*info.dlpi_phdr.add(i);
                if ph.p_type == libc::PT_LOAD && ph.p_flags & libc::PF_X != 0 {
                    add_range(info.dlpi_addr as usize + ph.p_vaddr as usize, ph.p_memsz as usize);
                }
            }
        }
        0
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        libc::dl_iterate_phdr(Some(each), std::ptr::null_mut());
    });
}

/// Untested: written from the Mach-O headers, compiled only by `cargo check`.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc points to the `mach2` crate for these; not worth a dependency
fn record_text_ranges() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        for i in 0..libc::_dyld_image_count() {
            let name = std::ffi::CStr::from_ptr(libc::_dyld_get_image_name(i)).to_bytes();
            if i != 0 && !name.windows(13).any(|w| w == b"libleanshared") {
                continue;
            }
            let header = libc::_dyld_get_image_header(i) as *const libc::mach_header_64;
            let slide = libc::_dyld_get_image_vmaddr_slide(i) as usize;
            let mut cmd = header.add(1) as *const libc::load_command;
            for _ in 0..(*header).ncmds {
                if (*cmd).cmd == libc::LC_SEGMENT_64 {
                    let seg = &*(cmd as *const libc::segment_command_64);
                    if seg.segname[..7].iter().map(|&c| c as u8).eq(*b"__TEXT\0") {
                        add_range(seg.vmaddr as usize + slide, seg.vmsize as usize);
                    }
                }
                cmd = (cmd as *const u8).add((*cmd).cmdsize as usize) as *const libc::load_command;
            }
        }
    });
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn record_text_ranges() {}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn interrupted_pc(ctx: *mut c_void) -> usize {
    (*(ctx as *const libc::ucontext_t)).uc_mcontext.gregs[libc::REG_RIP as usize] as usize
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn interrupted_pc(ctx: *mut c_void) -> usize {
    (*(ctx as *const libc::ucontext_t)).uc_mcontext.pc as usize
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn interrupted_pc(ctx: *mut c_void) -> usize {
    (*(*(ctx as *const libc::ucontext_t)).uc_mcontext).__ss.__pc as usize
}

#[cfg(not(any(
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
    all(target_os = "macos", target_arch = "aarch64")
)))]
unsafe fn interrupted_pc(_ctx: *mut c_void) -> usize {
    0
}

/// Runs on the check thread, at whatever instruction it was executing.
extern "C" fn on_kill_signal(_sig: c_int, _info: *mut libc::siginfo_t, ctx: *mut c_void) {
    let slot = KILLABLE.with(|k| k.get());
    if slot.is_null() {
        // Past the engine call: the check is delivering its result normally.
        return;
    }
    let slot = unsafe { &*slot };
    match slot.mode {
        KillMode::Park | KillMode::Escape => unsafe {
            // Refused (the stopper retries): outside Lean code, or at a place the shim or the runtime
            // says a stop would leave a lock held or an MT reference taken out (lf_shim_stop_unsafe).
            let pc = interrupted_pc(ctx);
            let why = if !slot.careful {
                0
            } else if !in_lean_code(pc) {
                6
            } else {
                sys::lf_shim_stop_unsafe(pc)
            };
            test_record_pc(pc, why as usize);
            if why != 0 {
                REFUSED_WHY[(why as usize) % 6].fetch_add(1, SeqCst);
                slot.refused_by[(why as usize).min(6)].fetch_add(1, SeqCst);
                slot.refused_pc.store(pc as usize, SeqCst);
                slot.refused.fetch_add(1, SeqCst);
                return;
            }
            slot.stopped_pc.store(pc as usize, SeqCst);
            slot.state.store(STOPPED, SeqCst);
            let pause = libc::timespec { tv_sec: 0, tv_nsec: 20_000 };
            loop {
                match slot.verdict.load(SeqCst) {
                    VERDICT_STAY => break,
                    VERDICT_RESUME => {
                        slot.state.store(RUNNING, SeqCst);
                        return;
                    }
                    _ => {
                        libc::nanosleep(&pause, std::ptr::null_mut());
                    }
                }
            }
            if slot.mode == KillMode::Escape {
                sys::lf_shim_escape(slot.jmp.get() as *mut c_void);
            }
            // for good: the allocator may reclaim what the check holds (crate::reclaim, E2)
            crate::reclaim::thread_parked();
            slot.state.store(KILLED, SeqCst);
            let mut all: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
            loop {
                libc::pause();
            }
        },
        KillMode::Exit => unsafe { libc::pthread_exit(std::ptr::null_mut()) },
        KillMode::None | KillMode::Cancel => {}
    }
}

/// Creates a joinable thread with the given stack size.
fn spawn_raw(
    stack: usize,
    f: unsafe extern "C-unwind" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
    out: *mut libc::pthread_t,
) -> Result<libc::pthread_t, c_int> {
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        libc::pthread_attr_init(&mut attr);
        libc::pthread_attr_setstacksize(&mut attr, stack);
        // a frame larger than the guard would jump over it: Lean's C has no stack probes
        libc::pthread_attr_setguardsize(&mut attr, FAULT_GUARD);
        let f: extern "C" fn(*mut c_void) -> *mut c_void = std::mem::transmute(f);
        let rc = libc::pthread_create(out, &attr, f, arg);
        libc::pthread_attr_destroy(&mut attr);
        if rc == 0 {
            Ok(*out)
        } else {
            Err(rc)
        }
    }
}

/// Runs `f` on a fresh thread with a Lean-sized stack, registered with and released from the
/// Lean runtime, and waits for it.
pub fn on_lean_thread<T: Send + 'static>(
    stack: usize,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || unsafe {
            sys::lf_shim_thread_enter();
            let r = f();
            sys::lf_shim_thread_exit();
            r
        })
        .map_err(|e| format!("cannot spawn a thread: {e}"))?
        .join()
        .map_err(|_| "thread panicked".to_string())
}

#[cfg(test)]
mod releasing_tests {
    use super::*;

    #[test]
    fn a_thread_in_the_free_loop_is_waited_for_with_a_growing_pause_and_a_bound() {
        assert!(in_free_loop("lr_free::rloop::free_loop+0x3c"));
        assert!(in_free_loop("lr_free::flush+0x10"));
        assert!(!in_free_loop("lean_apply_1+0x8"));
        let mut r = Releasing::default();
        let pauses: Vec<Duration> = std::iter::from_fn(|| r.next()).collect();
        assert_eq!(&pauses[..4], &[Duration::from_millis(1), Duration::from_millis(2), Duration::from_millis(4), Duration::from_millis(8)]);
        assert!(pauses.iter().all(|p| *p <= RELEASE_PAUSE_MAX));
        assert_eq!(pauses.iter().sum::<Duration>(), RELEASE_WAIT);
        // about 45 signals in 2 s instead of one a millisecond
        assert!(pauses.len() < 50, "{}", pauses.len());
        assert_eq!(r.waited, RELEASE_WAIT);
        assert!(r.next().is_none());
        // a stop outside the loop starts the next wait short
        let mut r = Releasing::default();
        r.next();
        r.next();
        r.left();
        assert_eq!(r.next(), Some(RELEASE_PAUSE_MIN));
        // not in the loop: no pause of its own
        assert_eq!(Releasing::default().pause(0), None);
    }

    #[test]
    fn a_stop_refused_elsewhere_is_retried_with_a_growing_pause_within_the_budget() {
        let mut r = Releasing::default();
        let pauses: Vec<Duration> = (0..8).map(|_| r.refused()).collect();
        assert_eq!(&pauses[..5], &[1, 2, 4, 8, 16].map(Duration::from_millis));
        assert!(pauses[5..].iter().all(|p| *p == REFUSED_PAUSE_MAX));
        // in the stop's budget: some 35 signals, not one a millisecond (409 in 500 ms in the rc7 soak)
        let mut r = Releasing::default();
        let (mut t, mut n) = (Duration::ZERO, 0);
        while t < STOP_BUDGET {
            t += r.refused();
            n += 1;
        }
        assert!(n < 40, "{n}");
        // the free loop's wait and its budget are its own
        assert_eq!(r.waited, Duration::ZERO);
        r.left();
        assert_eq!(r.refused(), RELEASE_PAUSE_MIN);
    }
}
