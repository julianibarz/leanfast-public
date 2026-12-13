//! The scheduler thread and the check workers.
//!
//! The scheduler is the only owner of the in-flight table, the FIFO queue and the worker table, so none
//! of them needs a lock. Everything reaches it as an [`Event`] through its inbox; it answers through
//! one-shot slots. Check workers receive one job at a time through their own inbox and report back with
//! an event. A worker holds nothing of ours while the engine runs.

use crate::crashlog::{self, Crash};
use crate::quarantine::{self, Kind};
use crate::server::{Shared, WriteOp, PRE};
use crate::warm;
use lf_core::cache::{self, CacheEntry, Lookup};
use lf_core::config::{Config, MemoryAnswer};
use lf_core::identity::Key;
use lf_core::json::Json;
use lf_core::platform;
use lf_core::restart;
use lf_core::threadmem;
use lf_core::sync::{Inbox, Reply, Stack};
use lf_core::verdict::AnswerPath;
use lf_core::{CancelToken, CheckRequest, CheckResponse};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What the victim policy sees of a running check.
#[derive(Clone, Debug)]
pub struct InFlightInfo {
    pub id: u64,
    pub file: String,
    /// Milliseconds since the engine started on it.
    pub running_ms: u64,
    /// Milliseconds since the request arrived.
    pub age_ms: u64,
    /// Clients waiting for this result.
    pub waiters: usize,
    /// Live bytes the engine attributes to this check (`Engine::check_memory`), if it can tell. The
    /// estimate contains what the process grew by beside the check: it is no evidence on its own.
    pub mem_bytes: Option<u64>,
    /// Fresh memory the threads that work for this check have touched since it started
    /// (`lf_core::threadmem`), where the host counts it for every thread, Lean's pool included.
    pub thread_bytes: Option<u64>,
}

/// Picks the check to cancel among the running ones; `None` cancels nothing.
pub type VictimPolicy = fn(&[InFlightInfo]) -> Option<u64>;

/// Default for the `shed` command: the check that started last has the least work to lose.
pub fn newest_check(running: &[InFlightInfo]) -> Option<u64> {
    running.iter().min_by_key(|c| (c.running_ms, std::cmp::Reverse(c.id))).map(|c| c.id)
}

/// Default for the memory watchdog at the hard limit: the check whose own threads have touched the
/// most fresh memory when that figure is there for every running check; else the largest by the
/// engine's figure when that is there for every one; otherwise the one that has been running longest.
pub fn largest_or_longest(running: &[InFlightInfo]) -> Option<u64> {
    if running.iter().all(|c| c.thread_bytes.is_some()) {
        running.iter().max_by_key(|c| (c.thread_bytes, std::cmp::Reverse(c.id))).map(|c| c.id)
    } else if running.iter().all(|c| c.mem_bytes.is_some()) {
        running.iter().max_by_key(|c| (c.mem_bytes, std::cmp::Reverse(c.id))).map(|c| c.id)
    } else {
        running.iter().max_by_key(|c| (c.running_ms, std::cmp::Reverse(c.id))).map(|c| c.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutcomeKind {
    Verdict,
    /// Stopped by the server: the client prints `reason` and exits with `exit_code`.
    Killed,
    /// The check could not be checked: as `Killed`, with `INTERNAL_ERROR` and path "error".
    Error,
    /// The server leaves for a fresh process: the client sends the request again.
    Retry,
}

pub(crate) struct Outcome {
    pub kind: OutcomeKind,
    pub exit_code: i32,
    /// Shared, not copied, by the answer, its replay and the store's entry: it can be gigabytes.
    pub stdout: Arc<Vec<u8>>,
    pub stats_json: String,
    pub path: AnswerPath,
    pub reason: String,
    pub check_id: u64,
    pub queue_ms: f64,
    pub run_ms: f64,
    /// `queue_ms` by what kept the check from starting.
    pub hold: Holds,
    /// The engine's figure for the check at the last memory poll, and the largest (as `i64`).
    pub mem: Option<(u64, i64)>,
    /// Fresh memory the check's own threads touched (`lf_core::threadmem`), as of its end or the last poll.
    pub mem_thread: Option<u64>,
    /// The most its own threads held (the allocator's live bytes, else their share) at any memory poll
    /// or at its end, and the per-check limit it ran under (its lane's: 0, none): every check's peak
    /// against the threshold at which it would have been stopped, in its verdict line.
    pub mem_peak_limit: Option<(u64, u64)>,
    /// Bits of `EVENTS`.
    pub events: u16,
    /// What a bug bundle of this answer takes with it (a stall's stack dump).
    pub attach: Option<std::path::PathBuf>,
}

/// The exit status of a request that could not be checked (`EX_SOFTWARE`).
pub(crate) const INTERNAL_ERROR: i32 = 70;

/// What kept a queued check from starting: the reasons of `admission_hold`, no free check thread,
/// the server leaving or stopping, and anything else (the moment between arrival and start).
pub(crate) const HOLDS: [&str; 7] = ["capacity", "memory", "draining", "slot", "restart", "other", "crash_solo"];
const HOLD_SLOT: usize = 3;
const HOLD_RESTART: usize = 4;
const HOLD_OTHER: usize = 5;
/// Time in the queue, indexed like `HOLDS`.
pub(crate) type Holds = [Duration; HOLDS.len()];

/// What the quarantine and the memory limits did to a request or its check, as the verdict line names it.
/// `memory_retry`: this attempt was stopped for memory and the check runs again in the server; the
/// line of the attempt that answers has `retried`. `memory_killed`: the server answered "killed" for
/// memory on its own authority (a check over `memory_check_gb` by both figures, one stopped a second
/// time, a quarantine hit for one, or `memory_victim_answer` "killed").
/// `isolated`: this attempt is the isolated rerun after a decline or a panic. `server_killed`: the
/// client was answered "killed" on the server's own authority (time, memory, capacity, quarantine),
/// not because someone asked for it (`cancel`, `shed`).
pub(crate) const EVENTS: [&str; 13] = [
    "quarantine_hit",
    "quarantined",
    "check_limit",
    "memory_victim",
    "memory_retry",
    "memory_killed",
    "retried",
    "isolated",
    "server_killed",
    "heavy",
    "solo",
    "memory_culprit",
    "exit_cut",
];
pub(crate) const QUARANTINE_HIT: u16 = 1;
const QUARANTINED: u16 = 2;
pub(crate) const CHECK_LIMIT: u16 = 4;
const MEMORY_VICTIM: u16 = 8;
const MEMORY_RETRY: u16 = 16;
const MEMORY_KILLED: u16 = 32;
const RETRIED: u16 = 64;
const ISOLATED: u16 = 128;
const SERVER_KILLED: u16 = 256;
/// This attempt ran in the heavy lane (after a stop for memory, or in flight at a memory exit before).
const HEAVY: u16 = 512;
/// This attempt ran alone in the solo lane.
const SOLO: u16 = 1024;
/// Alone in the solo lane and over its limit: answered "killed: memory, N GB, culprit", with a bundle.
pub(crate) const MEMORY_CULPRIT: u16 = 2048;
/// The check was running when the server left for a fresh process: the exit cut it (`Sched::restart`).
const EXIT_CUT: u16 = 4096;

pub(crate) struct Answer {
    pub outcome: Arc<Outcome>,
    /// This request did not start the check; it joined one already in flight.
    pub joined: bool,
}

/// Where a request thread waits for the scheduler.
pub(crate) struct Slot {
    pub reply: Reply<Answer>,
    /// The check this request waits for, set by the scheduler.
    pub flight: AtomicU64,
    /// When the request thread handed the request over.
    pub sent: Instant,
    /// Set by the scheduler before it answers or queues the request, in nanoseconds: from `sent` until
    /// it was queued or answered, and of that the look for an unconfirmed result or a running twin, and
    /// the quarantine's.
    pub pre_ns: [AtomicU64; 3],
    /// Attempts of the check that ended without an answer while the check runs again in the server
    /// (stopped for memory, or the engine declined): the request thread writes a verdict line for each
    /// and waits on.
    pub interim: Stack<Arc<Outcome>>,
    /// The request's `LEAN_PATH`, as it spelled it.
    pub lean_path: String,
    /// Its check runs (not queued, nor held for another run): an end of the server now is one the
    /// request may have caused (`proto::Response::Running`).
    pub running: AtomicBool,
    /// The run time of the request's check in servers that left before answering it
    /// (`proto::RAN_ENV`): its deadline counts it.
    pub ran_before: Duration,
    /// Set before a "retry" answer: the run time of the check here and before, in milliseconds
    /// (`proto::Response::RetryRan`).
    pub ran_total_ms: AtomicU64,
}

impl Slot {
    pub fn new(lean_path: &str) -> Self {
        Slot {
            reply: Reply::new(),
            flight: AtomicU64::new(0),
            sent: Instant::now(),
            pre_ns: Default::default(),
            interim: Stack::new(),
            lean_path: lean_path.to_string(),
            running: AtomicBool::new(false),
            ran_before: Duration::ZERO,
            ran_total_ms: AtomicU64::new(0),
        }
    }
}

/// What `submit` measured of a request.
#[derive(Default)]
struct Took {
    unconfirmed: Duration,
    quarantine: Duration,
    queued: Option<Instant>,
}

/// The allocator's trims (`Sched::give_back`): at most one per `TRIM_EVERY`.
#[derive(Default)]
struct GiveBackCount {
    runs: u64,
    bytes: u64,
    last: Option<Instant>,
    /// What the last one gave back, why, and the footprint before and after.
    last_json: Option<Json>,
    /// The server went idle and has not trimmed since.
    idle_due: bool,
    was_busy: bool,
    /// Without the escalation: the footprint was over the soft or hard limit at the last poll.
    plain_over: bool,
}

const TRIM_EVERY: Duration = Duration::from_secs(1);

fn nanos(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

/// A memory figure of the engine for a log line. A figure that went below zero in the engine's
/// arithmetic would otherwise show as 16 million terabytes.
/// Each thread that works for check `id` now: its tid, its state (running, or the system call it
/// waits in) and, from a `prof::threads_now` snapshot, the function of its pc.
fn threads_of(id: u64, snapshot: Option<&Json>) -> Vec<String> {
    let mut threads = Vec::new();
    threadmem::each_thread(|_, tid, check| {
        if check == id {
            threads.push(tid);
        }
    });
    let pc_of = |tid: u32| -> Option<u64> {
        snapshot?.get("threads")?.as_arr()?.iter().find(|t| t.get("tid").and_then(Json::as_u64) == Some(tid as u64)).and_then(|t| {
            u64::from_str_radix(t.get("pc")?.as_str()?.trim_start_matches("0x"), 16).ok()
        })
    };
    threads
        .iter()
        .map(|&tid| {
            let state = match threadmem::thread_waiting(tid) {
                threadmem::Waiting::Running => "running".to_string(),
                threadmem::Waiting::Futex => "futex".to_string(),
                threadmem::Waiting::Other(nr) => format!("syscall {nr}"),
                threadmem::Waiting::Unknown => "?".to_string(),
            };
            let at = pc_of(tid).map(|pc| format!(" at {}", lf_core::sym::name_now(pc))).unwrap_or_default();
            format!("{tid} {state}{at}")
        })
        .collect()
}

/// A thread line of `threads_of` whose pc is in the allocator's free loop (`lr_free`).
fn releasing_memory(thread: &str) -> bool {
    thread.contains("free_loop") || thread.contains("lr_free")
}

/// "outside Lean's code 12, reference window 3".
fn refusal_text(by: &[u64; 6]) -> String {
    let parts: Vec<String> = by.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, n)| format!("{} {n}", REFUSAL_REASONS[i])).collect();
    parts.join(", ")
}

/// The allocator's figures (`server::alloc_stats_json`) for a log line.
fn alloc_text(s: &Json) -> String {
    let b = |k: &str| s.get(k).and_then(Json::as_u64);
    let mb = |k: &str| mb_text(b(k));
    let mut t = format!(
        "allocator committed {}, resident at most {}, free {}, cached large {}, large live {}, given back {} (not reused since; {} in all, {} purges, {} syscalls)",
        mb("committed_bytes"),
        mb("resident_bytes"),
        mb("free_bytes"),
        mb("cached_large_bytes"),
        mb("large_live_bytes"),
        mb("purged_bytes"),
        mb("released_total_bytes"),
        b("purge_runs").unwrap_or(0),
        b("purge_syscalls").unwrap_or(0)
    );
    // the page walk's and glibc's figures, from a runtime that fills them
    if b("live_bytes").is_some() {
        t += &format!(
            "; live {}, free in used pages {} ({} waiting for their owner), pages current {}, partial {}, full {}, abandoned {} ({} live), uncarved {}, free young {}, pinned {}, split pages {}; glibc {} ({} used, {} free); purge thread {} after {} rounds",
            mb("live_bytes"),
            mb("free_in_use_bytes"),
            mb("remote_wait_bytes"),
            mb("pages_current_bytes"),
            mb("pages_partial_bytes"),
            mb("pages_full_bytes"),
            mb("pages_abandoned_bytes"),
            mb("abandoned_live_bytes"),
            mb("uncarved_bytes"),
            mb("young_bytes"),
            mb("pinned_bytes"),
            b("split_pages").unwrap_or(0),
            mb("glibc_os_bytes"),
            mb("glibc_used_bytes"),
            mb("glibc_free_bytes"),
            s.get("ticker_state").and_then(Json::as_str).unwrap_or("unknown"),
            b("ticker_runs").unwrap_or(0)
        );
    }
    t
}

fn mb_text(mem: Option<u64>) -> String {
    match mem {
        Some(m) => format!("{} MB", (m as i64) >> 20),
        None => "no figure".to_string(),
    }
}

pub(crate) enum WorkResult {
    Response(CheckResponse),
    /// The result appeared in the cache between the client's lookup and the start of the check.
    Cached(CacheEntry),
    Panic(String),
}

pub(crate) enum Event {
    /// `cacheable`: the key identifies the dependencies by content, so the result may be stored.
    /// `deps`: the engine's dependency fingerprint that went into the key, if it gave one.
    /// `warm`: a header of the warm-up, not a client's check.
    /// `suspect`: handed over by a client as a suspect of a crash or stall elsewhere (`proto::SUSPECT_ENV`).
    Submit { key: Key, req: CheckRequest, slot: Arc<Slot>, cacheable: bool, deps: Option<Arc<str>>, warm: bool, suspect: bool },
    /// The client of `slot` went away.
    Leave { slot: Arc<Slot> },
    Done { wid: u64, id: u64, result: WorkResult, run_ms: f64, kept_out: KeptOut },
    WorkerGone { wid: u64 },
    /// The writer has dealt with the cache entry for `key`.
    Stored { key: Key },
    /// `reset`: a new counting period starts after this answer.
    Status { reply: Arc<Reply<String>>, reset: bool },
    Cancel { id: u64, reply: Arc<Reply<String>> },
    Shed { reply: Arc<Reply<String>> },
    QuarantineClear { reply: Arc<Reply<String>> },
    Shutdown { reply: Option<Arc<Reply<String>>> },
}

/// Why a verdict must not be stored or shared although its key is by content.
#[derive(Clone, Copy, Default)]
pub(crate) struct KeptOut {
    /// The engine's dependency fingerprint after the check differs from the one in the key: something
    /// under the search path changed while the check ran.
    deps_changed: bool,
    /// The output contains the text of a `LEAN_PATH` entry (the message for an import that is not
    /// found prints the search path), and that text is not in the key.
    names_path: bool,
    /// The imports keep process-wide mutable state of a user module (engine stats `processState`):
    /// the result is not a function of the key.
    process_state: bool,
}

enum Job {
    Check { req: Arc<CheckRequest>, cancel: CancelToken, key: Key, cacheable: bool, deps: Option<Arc<str>>, isolated: bool },
    Exit,
}

/// Where a check runs, for memory (`Sched::next_admissible`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// With everything else.
    Shared,
    /// Stopped for memory once, or in flight at a memory exit of a server before: the heavy checks
    /// run as many at a time as their measured peaks fit under the soft limit (one always), those of
    /// a memory exit 1, 2, 4 at a time.
    Heavy,
    /// One at a time, with its memory reserved (its need, at most its limit): it starts when the
    /// footprint and the reservation fit under the soft limit, and others start beside it while they
    /// fit beside what it has not taken yet. Its limit is `memory_solo_gb`; over it, it is the culprit.
    Solo,
}

impl Lane {
    fn name(self) -> &'static str {
        match self {
            Lane::Shared => "shared",
            Lane::Heavy => "heavy",
            Lane::Solo => "solo",
        }
    }
}

struct Flight {
    key: Key,
    cacheable: bool,
    req: Arc<CheckRequest>,
    cancel: CancelToken,
    deps: Option<Arc<str>>,
    warm: bool,
    waiters: Vec<Arc<Slot>>,
    /// Another request has joined this check at some time.
    joined: bool,
    submitted: Instant,
    /// Worker and start time once dispatched.
    running: Option<(u64, Instant)>,
    /// While queued: time charged so far by reason, the present reason and since when.
    hold: Holds,
    held_by: usize,
    held_since: Instant,
    /// The engine's figure at the last memory poll and the largest, while running; the figure of the
    /// present poll, if the engine gave one.
    mem: Option<(u64, i64)>,
    /// The engine's figure at the last memory poll, charged (`charge`): no more than its own.
    mem_poll: Option<u64>,
    /// The engine's figure itself: the growth of the process since the check began, for status.
    mem_raw: Option<u64>,
    /// What it holds, as of the last memory poll (`sample_check_memory`): the allocator's live bytes for
    /// its tag when the runtime counts them (`Shared::live_bytes`); else its share of the memory the
    /// process really holds, what its own threads touched scaled down so that the running checks'
    /// figures sum to no more than the footprint's growth over the idle base. At its end, the larger
    /// of that and its end figure.
    thread: Option<u64>,
    /// What its own threads touched (fresh pages faulted in), as of the last memory poll: grows with
    /// every page the allocator gives back and faults in again, so it is no measure of what it holds.
    touched: Option<u64>,
    /// The least it can hold, as of the last memory poll: what is left of the footprint's growth over
    /// the idle base once every other check (given-up ones too) is charged all it touched, at most its
    /// own touched pages. Stops go by this (`police_check_memory`): a churner beside checks that hold
    /// memory is not charged with theirs, as `thread`'s proportional share would. A lone check reads
    /// its share.
    floor: Option<u64>,
    /// Bits of `EVENTS`.
    events: u16,
    /// 1, or 2 for the run after an attempt that was stopped for memory.
    attempt: u8,
    /// The isolated rerun after the engine declined or panicked (`Engine::check_isolated`).
    isolated: bool,
    /// Held for that run until the stopped attempt (this id) has ended and the pressure is gone.
    held_for: Option<u64>,
    /// Its bytes were running when a server crashed: it runs alone and isolated (`crashlog`).
    suspect: bool,
    /// What a suspect's own threads held at the crash (0: not known): the smallest runs first.
    suspect_peak: u64,
    /// The growth of `touched` over the last `RATE_WINDOW_S` (since its first figure while younger);
    /// times `touched_scale`, that of `thread`. With the allocator's live bytes, the growth of `thread`
    /// itself (`Sched::rate_scale`).
    thread_rate: Rate,
    lane: Lane,
    /// The most its own threads touched in earlier attempts (and in servers before), for the heavy lane.
    peak: u64,
    /// In flight at a memory exit of a server before: admitted in stages (`Sched::stage`).
    staged: bool,
    /// Run time of the request's attempts before this one (stopped for memory and run again, or the
    /// isolated rerun): the deadline (`timeout_s`) counts the run time of all of them.
    ran_before: Duration,
    /// Stopped over the shared lane's limit: its next run is in the solo lane.
    to_solo: bool,
    /// Attempts stopped for memory so far.
    mem_stops: u8,
    /// What the heavy lane counts it for: its peak, twice that when it was stopped still growing (it
    /// would have grown on).
    need: u64,
    /// Since when it has been still: every thread that works for it waits in a futex, and the process
    /// outside the scheduler thread has used no processor time to speak of (`police_stalls`).
    still_since: Option<Instant>,
    /// When it was last put in the queue (`enqueue`): how long a retry has waited (`next_admissible`).
    queued_at: Option<Instant>,
    /// The most its own threads held in this attempt (`Outcome::mem_peak_limit`).
    thread_peak: u64,
    /// The per-check limit of its lane when it started (`police_check_memory`; 0: none).
    stop_at: u64,
}

/// How far past the abort limit the server goes on stopping checks before it leaves (`police_abort`):
/// `ABORT_MARGIN_MAX` and half of what the machine (`ram`, MemTotal) has over the abort limit, whichever
/// is less; 0 when the abort limit is at or over the machine's memory.
fn abort_margin(abort: u64, ram: u64) -> u64 {
    ABORT_MARGIN_MAX.min(ram.saturating_sub(abort) / 2)
}

/// `abort_margin` on this machine: with its memory known (`ServerOptions::machine_memory`), also no
/// more than keeps abort + margin within `Config::abort_cap` (rc9j: RSS 62.0 GB on a 62 GB VM).
fn abort_margin_of(shared: &Shared) -> u64 {
    let abort = shared.cfg.memory_abort_bytes;
    match shared.machine_memory {
        0 => abort_margin(abort, platform::physical_memory_bytes()),
        ram => lf_core::config::Config::abort_margin_on(abort, ram),
    }
}

/// How far short of its own `limit` a check that grows by `rate` bytes/s is stopped: what it grows
/// by over the stop path's `latency` seconds, at most a quarter of the limit.
fn own_lead(rate: f64, latency: f64, limit: u64) -> u64 {
    if rate <= 0.0 || limit == 0 { 0 } else { ((rate * latency) as u64).min(limit / 8) }
}

/// A check stopped at its own limit (`Sched::overshoots`).
struct Overshoot {
    file: String,
    limit: u64,
    at_cancel: u64,
    rate: f64,
    at: Instant,
    most: u64,
}

/// The time a check stopped at its own limit goes on growing, before any is measured (seconds), and
/// the bounds of the measured median (`Sched::growth_stop_s`).
/// Before any is measured, the least (a guess would cut checks that plateau under their limit: a heavy
/// check rising by 4 GB/s to 33 GB under a 35 GB limit was cut at 31 GB with 1.0 s).
const GROWTH_STOP_INIT_S: f64 = GROWTH_STOP_MIN_S;
const GROWTH_STOP_MIN_S: f64 = 0.25;
const GROWTH_STOP_MAX_S: f64 = 5.0;

/// Near a limit the memory is polled this often (or `memory_poll_ms`, if less): a check that grows by
/// 2 GB/s goes 500 MB past its stop point in a 250 ms poll.
const NEAR_LIMIT_POLL: Duration = Duration::from_millis(50);

/// `Outcome::mem_peak_limit` of a check: where its own threads are counted.
fn peak_limit(fl: &Flight) -> Option<(u64, u64)> {
    fl.thread.map(|t| (fl.thread_peak.max(t), fl.stop_at))
}

impl Flight {
    /// Charges the time since the last change of reason.
    fn charge_hold(&mut self, now: Instant) {
        self.hold[self.held_by] += now.saturating_duration_since(self.held_since);
        self.held_since = now;
    }
}

/// The answer for the culprit of the memory limits (alone in the solo lane), by what its threads touched.
/// Stops for memory after which a check runs in the solo lane, if it is not there before.
const SOLO_AFTER_STOPS: u8 = 3;
/// Stops for memory after which a solo check no longer starts beside new checks (`solo_fits`).
const BESIDE_STOPS_MAX: u8 = 3;
/// A check stopped for memory this many times is the hard limit's victim only after every check stopped
/// fewer times (`victim_by_reservation`).
const SPARE_AFTER_STOPS: u8 = 2;

/// A retry: a request whose check ran before (in a server that left, or here before a stop for memory:
/// `ran_before`, `attempt`), or one in flight at a memory exit before (`staged`). Queued ahead of new
/// work (`Sched::enqueue`).
fn is_retry(fl: &Flight) -> bool {
    !fl.warm && (fl.ran_before > Duration::ZERO || fl.attempt > 1 || fl.staged || fl.mem_stops > 0)
}

/// A retry its lane has kept waiting this long holds back new work behind it (`next_admissible`).
const RETRY_HOLD: Duration = Duration::from_secs(10);
/// A retry that has waited this long starts whatever its lane says (`next_admissible`).
const RETRY_FORCE: Duration = Duration::from_secs(60);

/// The lane of the next run of a check stopped for memory: the solo lane when it was over the shared
/// lane's own limit or has been stopped `SOLO_AFTER_STOPS` times; otherwise the heavy lane, which
/// sizes itself on the peaks it measured (higher with each stop).
fn next_lane(fl: &Flight) -> Lane {
    if fl.to_solo || fl.lane == Lane::Solo || fl.mem_stops + 1 >= SOLO_AFTER_STOPS {
        Lane::Solo
    } else {
        Lane::Heavy
    }
}

fn culprit_reason(bytes: u64) -> String {
    format!("killed: memory, {}, culprit", gb_text(bytes))
}

fn culprit_detail(bytes: u64) -> String {
    format!("{}, culprit", gb_text(bytes))
}

/// "N GB" (one decimal below 10 GB).
fn gb_text(bytes: u64) -> String {
    let gb = bytes as f64 / (1u64 << 30) as f64;
    if gb < 10.0 { format!("{gb:.1} GB") } else { format!("{gb:.0} GB") }
}

/// The figures of a check stopped for memory, for its answer and the quarantine.
fn memory_detail(raw: Option<u64>, thread: Option<u64>) -> String {
    let engine = match raw {
        Some(_) => format!("the engine's figure {}", mb_text(raw)),
        None => "the engine gave no figure".to_string(),
    };
    match thread {
        Some(t) => format!("{engine}, its own threads touched {}", mb_text(Some(t))),
        None => engine,
    }
}

/// What a check is charged for memory: the engine's figure (the growth of the whole process since
/// the check began) capped by what its own threads account for, where the host counts them: with the
/// allocator's count, that count itself. Memory no check's tag or threads hold (given-up checks,
/// abandoned pages, the engine's own) is reported as unattributed and charged to none (rc9i,
/// lf-bench-9: c7e519e8e446_review, 2.5 GB alone, was charged 27-34 GB of a neighbour's growth beside
/// its own 6 MB, and 304046790819_search 31.1 GB, stock 1.7 GB).
fn charge(live: bool, engine: u64, own: Option<u64>) -> u64 {
    match (live, own) {
        (true, Some(t)) => t,
        (false, Some(t)) => engine.min(t),
        (_, None) => engine,
    }
}

/// The figures a check's response carries for its end (`stats` of the embedded engine): the engine's
/// figure (`memEndBytes`) and its own threads' (`threadMemBytes`). A check shorter than the memory
/// poll has no other figure. With the allocator's count (`live_end`, read as the check ends) that is
/// its own threads' figure instead of what they touched.
fn end_figures(fl: &mut Flight, stats_json: &str, live_end: Option<u64>) {
    if let Some(t) = live_end {
        fl.thread = Some(fl.thread.map_or(t, |p| p.max(t)));
    }
    let Ok(j) = Json::parse(stats_json) else { return };
    if let (None, Some(t)) = (live_end, j.get("threadMemBytes").and_then(Json::as_u64)) {
        fl.thread = Some(fl.thread.map_or(t, |p| p.max(t)));
    }
    if let Some(m) = j.get("memEndBytes").and_then(Json::as_u64) {
        // charged by its peak own figure: the end figure of the process is no more its own
        let m = charge(live_end.is_some(), m, fl.thread.map(|t| t.max(fl.thread_peak)));
        let peak = fl.mem.map_or(m as i64, |(_, p)| p.max(m as i64));
        fl.mem = Some((m, peak));
    }
    fl.thread_peak = fl.thread_peak.max(fl.thread.unwrap_or(0));
}

struct Busy {
    id: u64,
    file: String,
    req: Arc<CheckRequest>,
    started: Instant,
    /// The request's run time in attempts before this one (`Flight::ran_before`).
    ran_before: Duration,
    cancelled_at: Option<Instant>,
    /// Why it was cancelled: decides whether a check that does not stop is quarantined, and whether a
    /// growing one may be stopped by force before the grace period ends.
    why: Option<Why>,
    /// Past its grace while in its header pass: left to finish its import (`tick`).
    spared: bool,
    /// For a cancelled check: what its own threads touched (the engine's figure where the host does
    /// not count by thread) at the cancel and at the last memory poll since. The same kind of figure
    /// both times: a scaled share at the cancel against touched pages later read as growth.
    held: Option<(u64, u64)>,
    /// What its clients were answered when it was stopped: exit code and what for.
    answered: Option<(i32, &'static str)>,
    /// The footprint at its cancel: its real growth since is at most the footprint's.
    footprint_at_cancel: u64,
}

struct Worker {
    inbox: Arc<Inbox<Job>>,
    retired: Arc<AtomicBool>,
    handle: JoinHandle<()>,
    busy: Option<Busy>,
    /// Runs one header of the warm-up and ends; not one of the `concurrency` check threads.
    warm: bool,
}

/// A worker whose cancelled check did not return within the grace period.
/// What a given-up check holds: with the allocator's count per check (`ServerOptions::live_bytes`), its
/// live bytes now, which fall as its memory is reclaimed; without it, the most its threads touched
/// since it was given up. Either less what is in the idle base (taken in at a poll with nothing
/// running); once its threads have ended, less what the footprint has fallen by since (what they left
/// behind, a forced stop's leak, stays until a restart; what was freed comes off). The sum over all
/// given-up checks is capped by the footprint's growth over the idle base (`given_up_bytes`): touched
/// pages count again every page given back and faulted in anew (rc9b, lf-bench-9: 66.8 GB "held" in a
/// footprint of 37.4 GB), and no decision rests on more than the process holds.
#[derive(Clone, Copy, Default)]
struct GivenUpHeld {
    bytes: u64,
    /// Its threads' figure when it was given up (or at the first poll after, if not known then): what
    /// they touched since is its growth after the give-up (`tearing_down`).
    at_give_up: Option<u64>,
    /// The allocator's live bytes of its tag (`Shared::live_bytes`), at the first poll after the give-up
    /// and now: exact where touched pages are not (a page given back and touched again counts twice).
    live: Option<(u64, u64)>,
    /// Touched bytes already in the idle base.
    base: u64,
    /// The footprint when its last thread ended.
    ended_at: Option<u64>,
}

impl GivenUpHeld {
    fn now(&self, footprint: u64) -> u64 {
        let held = self.bytes.saturating_sub(self.base);
        match self.ended_at {
            Some(fp) => held.saturating_sub(fp.saturating_sub(footprint)),
            None => held,
        }
    }
}

struct Lost {
    id: u64,
    file: String,
    since: Instant,
    /// What the threads that still work for its check have touched, as of the last memory poll.
    thread: Option<u64>,
    /// When the engine's call returned (it gave the check up) while threads still worked for the check:
    /// the entry stays, counted as a stopping check (occupancy, memory, the allocator's tag), until
    /// they end or go inert (`police_stopping`).
    returned: Option<Instant>,
    /// Start of the present window of `police_stopping` and the processor time its threads had used.
    window: Option<(Instant, u64)>,
    /// Since when its threads have used no processor while its reclaim is still pending
    /// (`allocstat::release_held`): asleep or waiting outside an allocation (an `IO.sleep`, a lock, a
    /// condition), not parked at one. Kept, its memory counted, until its reclaim answers or its
    /// threads end; no slot meanwhile (`occupying_lost_workers`).
    waiting: Option<Instant>,
}

/// A given-up check whose engine call returned and whose threads used less processor than this over
/// `STOPPING_WINDOW` is inert (parked at an allocation, or waiting for good): no longer counted.
const STOPPING_CPU: Duration = Duration::from_millis(20);
const STOPPING_WINDOW: Duration = Duration::from_secs(1);

/// `lost` entries of a check that returned after its cancel while threads of Lean's pool still worked
/// for it (`orphans_of`) are keyed by its id with this bit, not by a worker.
const ORPHAN_KEY: u64 = 1 << 63;

/// The threads that work for check `id` now (`threadmem`: check threads and tasks of Lean's pool).
fn check_threads(id: u64) -> Vec<u32> {
    let mut tids = Vec::new();
    threadmem::each_thread(|_, tid, check| {
        if check == id && tid != 0 {
            tids.push(tid);
        }
    });
    tids
}

#[derive(Clone, Copy)]
enum Why {
    Timeout,
    /// `cancel ID` on the kill API.
    Api,
    /// `shed` on the kill API.
    Shed,
    /// The memory policy, answered "killed".
    Memory(MemKill),
    /// The memory policy, for a header of the warm-up: nobody waits for another run.
    MemoryWarm,
    /// The memory policy without evidence that this check is the one that grows: it runs again in the
    /// server once the pressure is gone.
    MemoryRetry,
    /// The machine's capacity level is critical.
    Capacity,
    /// No client waits for the result any more.
    Unwanted,
    /// The server leaves for a fresh process.
    Restart,
    Shutdown,
}

impl Why {
    /// The kind of answer its clients got, as a bundle of a thread given up on names it.
    fn answered_as(self) -> &'static str {
        match self {
            Why::Timeout => "timeout",
            Why::Api => "cancelled",
            Why::Unwanted => "no client left",
            Why::Shed => "shed",
            Why::Memory(MemKill::Culprit) => "memory-culprit",
            Why::Memory(MemKill::Evidence) => "memory, over the limit",
            Why::Memory(MemKill::Configured) => "memory-victim",
            Why::MemoryWarm => "warm-up, no client",
            Why::MemoryRetry => "memory, requeued",
            Why::Capacity => "capacity",
            Why::Restart | Why::Shutdown => "retry",
        }
    }
}

/// How long a queued solo check may wait for memory before heavy work stops being admitted beside it
/// (small checks always are).
const SOLO_WAIT_BOUND: Duration = Duration::from_secs(30);

/// Real growth after its cancel past which a check cancelled for memory is given up at the first
/// poll that sees it grow (`police_cancelled_growth`).
const EARLY_FORCE_GROWTH: u64 = 1 << 30;

/// Real growth after its cancel under which a cancelled check is not growing (`police_cancelled_growth`):
/// a check that tears down what it built (the kernel's caches after its interrupt, gigabytes of hash
/// nodes freed one by one) still touches some pages, and the footprint moves with every other check.
/// T250 rc8: 6 of 11 given-up checks were stopped by force "still growing" with 0-17 MB more by their
/// own threads, their threads in `~type_checker::state`, `free_loop`, `mi_free`: the stop was refused
/// there (outside Lean's code) and the check counted as one that cannot be stopped.
const FORCE_MIN_GROWTH: u64 = 64 << 20;

/// How long a given-up check that does not grow may hold its memory over the hard limit before the
/// server leaves for a fresh process (`teardown_wait`): its threads end once they have freed what it
/// built (T250 rc8: tens of seconds for 10-14 GB of kernel caches).
const TEARDOWN_WAIT: Duration = Duration::from_secs(90);

/// The allocator's live bytes for check `id` (0 if the call panics).
fn read_live(live: &crate::server::LiveBytes, id: u64) -> u64 {
    catch_unwind(AssertUnwindSafe(|| (live.read)(id))).unwrap_or(0)
}

/// The system's transparent-huge-page mode and whether this process has them off (the host keeps them
/// with the allocator's live count per check, turns them off without it).
#[cfg(target_os = "linux")]
fn huge_pages_status() -> Json {
    let (mode, off) = lf_core::threadmem::huge_pages();
    Json::obj().with("mode", mode).with("off", off)
}

#[cfg(not(target_os = "linux"))]
fn huge_pages_status() -> Json {
    Json::Null
}

/// Files remembered as timed out (`Sched::timed_out`).
const TIMED_OUT_KEPT: usize = 1024;

/// Why a check runs again in the server (`Sched::run_again`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Again {
    Memory,
    Isolated,
}

/// Why a check stopped for memory is answered "killed".
#[derive(Clone, Copy, PartialEq, Eq)]
enum MemKill {
    /// Over `memory_check_gb` by both the engine's figure and its own threads' (`police_check_memory`).
    Evidence,
    /// `memory_victim_answer` "killed".
    Configured,
    /// Alone in the solo lane and over its limit (or stopped there at the process's limits).
    Culprit,
}

const RESTARTING: &str = "the server is restarting";
const SHUTTING_DOWN: &str = "the server is shutting down";

/// Distinct decline reasons counted by name; further ones count together.
const DECLINE_CLASSES: usize = 64;
const OTHER_DECLINES: &str = "(other reasons)";
/// Decline lines in the server log per minute; the rest are counted and mentioned.
const DECLINE_LINES_PER_MINUTE: u32 = 20;

/// A decline reason as the name of a counter: every run of digits becomes "N", so that reasons that
/// differ only in numbers count together, and the length is bounded.
fn reason_class(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len().min(200));
    let mut digits = false;
    for ch in reason.chars() {
        if out.len() >= 200 {
            out.push_str("...");
            break;
        }
        if ch.is_ascii_digit() {
            if !digits {
                out.push('N');
            }
            digits = true;
        } else {
            digits = false;
            out.push(if ch.is_control() { ' ' } else { ch });
        }
    }
    out
}

/// The counters a benchmark reads per phase: their values when the period began.
struct Mark {
    at: Instant,
    requests: u64,
    uncacheable: u64,
    answers: [u64; AnswerPath::ALL.len()],
    declines: HashMap<String, u64>,
    hold_ns: [u64; HOLDS.len()],
    pre_ns: [u64; PRE.len()],
}

/// One spell of the footprint above the limit at which the escalation starts, and how far it has gone.
struct Pressure {
    since: Instant,
    /// The check cancelled for it.
    victim: Option<Victim>,
    /// Since when no check has been running.
    idle_since: Option<Instant>,
    /// A cancelled check whose thread was given up and keeps its memory, while the footprint was under
    /// the hard limit and not growing: admission stays held and the running checks finish (`relieve`).
    held: Option<(u64, String)>,
    /// Logged that requests run one at a time instead of an idle exit (`escalate`).
    idle_runs_waiting: bool,
}

/// `victim_by_reservation`'s answer.
enum Reach {
    Pick(u64, String),
    /// No running check has a per-thread figure: the memory policy chooses (`memory_victim`).
    NoFigures,
    /// None that could be stopped holds a known share worth stopping it for: why.
    NoneKnown(String),
}

#[derive(Clone)]
struct Victim {
    id: u64,
    file: String,
    /// When its engine call was seen to have returned.
    ended: Option<Instant>,
}

/// No new check starts; the server leaves for a fresh process when the running checks have finished,
/// at the deadline at the latest.
struct Drain {
    since: Instant,
    deadline: Instant,
    /// "memory", or "stall": what the restart is recorded as.
    cause: &'static str,
    /// It cuts no running check (`police_held_memory`): past its deadline it waits for them.
    no_cut: bool,
    /// Past its deadline with checks running, waiting for them: logged once.
    past_deadline_logged: bool,
}

/// The machine's capacity level as far as it concerns us.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Ok,
    /// Start nothing new.
    High,
    /// Cancel everything.
    Critical,
}

struct Sched {
    shared: Arc<Shared>,
    next_id: u64,
    next_wid: u64,
    /// Queued and running checks that an identical request may still join.
    flights: HashMap<u64, Flight>,
    by_key: HashMap<Key, u64>,
    queue: VecDeque<u64>,
    /// Headers of the warm-up that have not started.
    warm_queue: VecDeque<u64>,
    /// Files answered "killed" at once.
    quarantine: quarantine::Table,
    /// Files (by their bytes) that timed out in this server: their next run starts in the heavy
    /// lane, so that a resubmitted long file cannot crowd the shared lane. Oldest dropped past
    /// `TIMED_OUT_KEPT`.
    timed_out: VecDeque<Key>,
    /// Checks whose threads were marked for parking (given up, or orphaned: `orphans_of`) and that
    /// still have threads: their figures in status (`given_up_checks`).
    marked: Vec<(u64, String)>,
    workers: HashMap<u64, Worker>,
    idle: Vec<u64>,
    lost: HashMap<u64, Lost>,
    /// Finished results the writer has not confirmed on disk yet.
    recent: HashMap<Key, Arc<Outcome>>,
    next_mem_poll: Instant,
    shed_allowed_at: Instant,
    release_allowed_at: Instant,
    /// Without the escalation (`memory_drain_s` 0): since when the footprint has been above the hard
    /// limit with no check left to cancel.
    idle_over_hard_since: Option<Instant>,
    /// Since when nothing has been running with the footprint above `memory_idle_restart_gb`.
    idle_over_restart_since: Option<Instant>,
    /// The most the footprint held, less the running checks' own figures, while the warm-up ran: what a
    /// fresh server comes back to. The idle limit is at least a quarter over it (`idle_limit`).
    warm_base: u64,
    /// When the engine was asked to let go of memory before an idle restart (`police_idle_memory`).
    idle_release_asked: Option<Instant>,
    /// Over the soft or hard limit with no check running: when the engine was asked to let go of memory
    /// before an exit (`released_for_exit`).
    exit_release_asked: Option<Instant>,
    /// The last `no_victim` line.
    no_victim_logged: Option<Instant>,
    /// Measured stop latency (cancel for memory to the end of the check's engine call), seconds, a
    /// moving average (`stop_latency`).
    stop_latency_s: f64,
    /// The last 16 measured times from a cancel for memory to the check's end; `stop_latency_s` is
    /// their median (a slow teardown of a given-up check does not inflate it).
    stop_latencies: VecDeque<f64>,
    /// Checks stopped at their own limit, by id: what they held and grew by at the cancel, when, and
    /// the most they held after it (`Overshoot`). At their end the growth after the cancel is logged and
    /// becomes a measured time to stop growing (`growth_stop_s`).
    overshoots: HashMap<u64, Overshoot>,
    /// The median of the last 16 measured times a check stopped at its own limit went on growing
    /// (its growth after the cancel over its rate at the cancel); `GROWTH_STOP_INIT_S` before any.
    growth_stops: VecDeque<f64>,
    growth_stop_s: f64,
    /// Over the abort limit since (`police_abort`), for the log.
    over_abort_since: Option<Instant>,
    /// This server has started a check. Before that, memory is not what checks left behind, and the
    /// next server would hold the same.
    ran_a_check: bool,
    pressure: Option<Pressure>,
    /// The footprint's growth over the last `RATE_WINDOW_S`, for the time left to the abort limit.
    footprint_rate: Rate,
    /// The last memory decision with the figures of every running check, for `status`.
    last_decision: Option<Json>,
    /// The allocator's give-back on request (`ServerOptions::give_back`, `give_back`).
    trims: GiveBackCount,
    /// Given-up checks whose threads are to be marked for parking once out of their header pass.
    park_later: Vec<u64>,
    /// How many requests of a memory exit before may run at once (`Lane::Heavy`, `staged`): 1, 2, 4,
    /// then 0 for no limit; and how many have ended at the present stage.
    stage: usize,
    stage_done: usize,
    /// The check running alone in the solo lane.
    solo_running: Option<u64>,
    /// Real growth / everything touched at the last memory poll, at most 1 (`sample_check_memory`).
    touched_scale: f64,
    /// Since when a queued solo check waits, and why (`note_solo_wait`).
    solo_wait: Option<(Instant, &'static str)>,
    /// The footprint at the last memory poll with nothing running; until there was one, the footprint
    /// less what the running checks' threads touched (`idle_seen`).
    idle_base: u64,
    /// Whether a memory poll has seen nothing running yet.
    idle_seen: bool,
    /// The sum of `given_up_held` at the last memory poll.
    given_up_bytes: u64,
    /// Of `given_up_bytes`, what checks tearing down hold (`tearing_down`), and those checks, at the
    /// last memory poll.
    tearing_bytes: u64,
    tearing_ids: HashSet<u64>,
    /// Memory of given-up checks since the last memory poll with nothing running (`GivenUpHeld`), by
    /// check id. Not in any running check's figure: it is taken out of the real growth the running
    /// checks' shares and floors divide.
    given_up_held: HashMap<u64, GivenUpHeld>,
    /// Check tags the allocator counts for (`Shared::live_bytes`) whose count is not released yet.
    live_tags: HashSet<u64>,
    /// Tags of cut checks (cancelled, or given up) kept counted after their check is gone, until their
    /// live count falls under `ENDING_FLOOR` or `TEARDOWN_WAIT` has passed: what they hold is on its
    /// way back, not unattributed (rc9j: 47.6 and 51.1 GB "unattributed" just after an abort cut, the
    /// cut check's figure 0 while its memory was still being freed).
    ending: HashMap<u64, Instant>,
    /// What those tags hold, of checks no worker runs and that are not given up (`release_live_tags`).
    ending_bytes: u64,
    /// The machine's memory, for the shared lane's limit per check (`Sched::check_limit`).
    ram: u64,
    drain: Option<Drain>,
    /// The server leaves for a fresh process: whatever is not answered yet is answered "retry".
    leaving: bool,
    /// Engine declines since start, by `reason_class`.
    declines: HashMap<String, u64>,
    /// Log lines about declines: start of the present minute, lines in it, declines not logged.
    decline_lines: (Instant, u32, u64),
    mark: Mark,
    next_capacity_poll: Instant,
    capacity: Level,
    /// The level as the capacity file spells it, for `status`.
    capacity_text: String,
    /// The disk level as the capacity file spells it ("ok" when the file or the member is missing).
    disk_text: String,
    capacity_read_errors: u64,
    stop_started: Option<Instant>,
    /// What keeps the queue from moving, as of the last look (an index of `HOLDS`).
    held_by: usize,
    /// Time clients' checks spent queued, by reason, in nanoseconds.
    hold_ns: [u64; HOLDS.len()],
    /// The per-check limit could not act for want of per-thread figures: logged once.
    no_thread_figures_logged: bool,
    /// Since when admission is held for memory mostly given-up checks hold (`police_held_memory`).
    held_by_given_up_since: Option<Instant>,
    /// The in-flight journal and the suspects of crashes.
    crash: Crash,
    /// The stall detector's figures (`police_stalls`).
    stall: Stall,
    /// Stack dumps written for given-up checks (`where_threads_are`).
    given_up_dumps: u32,
    /// `threadmem::parked_threads` at the last tick: a line in the log for each new park.
    parked_seen: u64,
    /// Stopping checks (`police_stopping`) whose last thread ended, and that went inert.
    stopping_ended: u64,
    stopping_inert: u64,
    /// Refused stops of given-up checks (`police_refusals`).
    refusals: Refusals,
}

/// The engine counts refused stop signals for the whole process only (`stop_refusals_by_reason`
/// in its status). Only threads the server asked it to kill get stop signals, so what the count
/// grows by while given-up checks still have threads is theirs; with several, each is credited
/// with all of it, and `shared_with` says so.
#[derive(Default)]
struct Refusals {
    /// The engine's counts at the last poll; none while no given-up check has threads.
    last: Option<[u64; 6]>,
    next_poll: Option<Instant>,
    checks: Vec<Refused>,
}

struct Refused {
    id: u64,
    file: String,
    since: Instant,
    by: [u64; 6],
    /// The most other given-up checks with threads seen at a poll while this one had some.
    shared_with: usize,
    /// Its threads when the line was logged, and when.
    threads: Vec<String>,
    /// One of them was in the allocator's free loop then: it gives memory back, outside Lean's code,
    /// so the stop signals are refused while it does (rc6 soak: 503 in 5 s).
    releasing: bool,
    logged: Option<Instant>,
}

/// A given-up check is shown as refusing its stop when its threads refused at least this many stop
/// signals over at least `REFUSED_OVER` since it was given up.
const REFUSED_MIN: u64 = 20;
const REFUSED_OVER: Duration = Duration::from_secs(5);
/// Its log line again at most this often while it goes on refusing.
const REFUSED_LOG_EVERY: Duration = Duration::from_secs(300);
const REFUSED_POLL: Duration = Duration::from_secs(1);
/// `stop_refusals_by_reason` by index.
const REFUSAL_REASONS: [&str; 6] = ["outside Lean's code", "deferred", "reference window", "task-manager lock", "outside lean_text", "counted lock"];

/// What `police_stalls` keeps between two looks.
struct Stall {
    next_poll: Instant,
    /// At the last look: when, the process's processor time, and this (the scheduler's) thread's.
    last: Option<(Instant, u64, u64)>,
    /// The directory of the last stack dump.
    last_dir: Option<String>,
}

/// A look per second. Progress is processor time used by the process outside this thread: any
/// thread a check may wait for (its own, Lean's pool, priming and handover threads that build index
/// sets, image and state writers, a thread that runs another header's import). The server's own
/// service threads use some while idle (measured: 5 to 8 ms per second on an idle server, most of it
/// the spool and scheduler polls; more while clients poll `status`), so less than `STALL_CPU_NS` per
/// second is none; one thread at work uses about a second per second.
const STALL_POLL: Duration = Duration::from_secs(1);
const STALL_CPU_NS: u64 = 50_000_000;

pub(crate) fn run(shared: Arc<Shared>) {
    // function names for the log lines of given-up checks, read in the background
    lf_core::sym::preload();
    let mut quarantine = quarantine::Table::load(&quarantine::file(&shared.layout), shared.cfg.quarantine_hours, platform::now_ms());
    let (mut crash, after, journal_err) = Crash::start_on(Some(&shared.layout.root), shared.cfg.quarantine_hours, shared.cfg.crash_solo_s, platform::now_ms(), shared.machine_memory);
    crash.keep_bytes = !shared.cfg.no_retention;
    for line in after.lines.iter().chain(&journal_err) {
        shared.log(line.clone());
    }
    for (hash, file, peak) in &after.memory_culprits {
        let detail = culprit_detail(*peak);
        if quarantine.add_with(*hash, Kind::Memory, file, detail.clone(), platform::now_ms()) {
            shared.counters.quarantined.fetch_add(1, Relaxed);
            shared.log(format!(
                "{file} ran alone when the server before left for memory: for {} h a request with the same bytes is answered \"{}\"",
                shared.cfg.quarantine_hours,
                culprit_reason(*peak)
            ));
            crate::server::file_bug_from_journal(&shared, "memory-culprit", hash, file, shared.cfg.memory_exit_code, format!("memory: {file} {detail}"), &after.lines);
        }
    }
    for (hash, file, detail) in &after.culprits {
        if quarantine.add_with(*hash, Kind::Crash, file, detail.clone(), platform::now_ms()) {
            shared.counters.quarantined.fetch_add(1, Relaxed);
            shared.counters.crash_quarantined.fetch_add(1, Relaxed);
            shared.log(format!("{file} crashed the server: for {} h a request with the same bytes is answered \"killed\" at once", shared.cfg.quarantine_hours));
            crate::server::file_bug_from_journal(&shared, "crash", hash, file, crashlog::CRASH_EXIT, format!("crash: {file} {detail}"), &after.lines);
        }
    }
    // Ended by its watchdog: each check that was in flight (its client sends it again).
    for (hash, file, why) in &after.watchdog_in_flight {
        crate::server::file_bug_from_journal(&shared, "watchdog", hash, file, crate::watchdog::EXIT_RESTART, why.clone(), &after.lines);
    }
    let now = Instant::now();
    let mut s = Sched {
        shared,
        next_id: 1,
        next_wid: 1,
        flights: HashMap::new(),
        by_key: HashMap::new(),
        queue: VecDeque::new(),
        warm_queue: VecDeque::new(),
        quarantine,
        timed_out: VecDeque::new(),
        marked: Vec::new(),
        workers: HashMap::new(),
        idle: Vec::new(),
        lost: HashMap::new(),
        recent: HashMap::new(),
        next_mem_poll: now,
        shed_allowed_at: now,
        release_allowed_at: now,
        idle_over_hard_since: None,
        idle_over_restart_since: None,
        warm_base: 0,
        idle_release_asked: None,
        exit_release_asked: None,
        no_victim_logged: None,
        stop_latency_s: STOP_LATENCY_INIT_S,
        stop_latencies: VecDeque::new(),
        overshoots: HashMap::new(),
        growth_stops: VecDeque::new(),
        growth_stop_s: GROWTH_STOP_INIT_S,
        over_abort_since: None,
        ran_a_check: false,
        pressure: None,
        footprint_rate: Rate::default(),
        last_decision: None,
        trims: GiveBackCount::default(),
        park_later: Vec::new(),
        stage: 0,
        stage_done: 0,
        solo_running: None,
        touched_scale: 1.0,
        solo_wait: None,
        idle_base: 0,
        given_up_held: HashMap::new(),
        given_up_bytes: 0,
        tearing_bytes: 0,
        tearing_ids: HashSet::new(),
        idle_seen: false,
        live_tags: HashSet::new(),
        ending: HashMap::new(),
        ending_bytes: 0,
        ram: 0,
        drain: None,
        leaving: false,
        declines: HashMap::new(),
        decline_lines: (now, 0, 0),
        mark: Mark {
            at: now,
            requests: 0,
            uncacheable: 0,
            answers: [0; AnswerPath::ALL.len()],
            declines: HashMap::new(),
            hold_ns: [0; HOLDS.len()],
            pre_ns: [0; PRE.len()],
        },
        next_capacity_poll: now,
        capacity: Level::Ok,
        capacity_text: String::new(),
        disk_text: "ok".to_string(),
        capacity_read_errors: 0,
        stop_started: None,
        held_by: HOLD_OTHER,
        hold_ns: [0; HOLDS.len()],
        no_thread_figures_logged: false,
        held_by_given_up_since: None,
        crash,
        stall: Stall { next_poll: now, last: None, last_dir: None },
        given_up_dumps: 0,
        refusals: Refusals::default(),
        parked_seen: 0,
        stopping_ended: 0,
        stopping_inert: 0,
    };
    if !after.culprits.is_empty() || !after.memory_culprits.is_empty() {
        s.save_quarantine();
    }
    s.ram = platform::physical_memory_bytes();
    if !s.crash.suspects.memory.is_empty() {
        s.stage = 1;
        s.shared.log(format!(
            "{} request(s) were in flight at memory exits before: they run 1 at a time, then 2, then 4",
            s.crash.suspects.memory.len()
        ));
    }
    if s.check_limit() > 0 {
        s.shared.log(format!("per-check memory limit: shared lane {} (with the server's footprint now)", gb_text(s.check_limit())));
    }
    s.ensure_workers();
    // The warm-up asks at once whether the machine has room for it.
    let shared = s.shared.clone();
    s.read_capacity(&shared.cfg);
    s.next_capacity_poll = now + Duration::from_millis(shared.cfg.capacity_poll_ms);
    let mut buf = VecDeque::new();
    loop {
        s.shared.sched.drain(&mut buf);
        while let Some(ev) = buf.pop_front() {
            s.handle(ev);
            s.note_holds(Instant::now());
        }
        let now = Instant::now();
        s.tick(now);
        s.note_holds(Instant::now());
        s.shared.sched_beat_ms.store(platform::now_ms(), Relaxed);
        if let Some(t) = s.stop_started {
            let grace = secs(s.shared.cfg.cancel_grace_s);
            if s.workers.values().all(|w| w.busy.is_none()) || now.duration_since(t) >= grace {
                break;
            }
        }
        let wait = s.next_wait(now);
        s.shared.sched.park(Some(wait));
    }
    s.finish();
}

/// Requests by how they were answered.
fn answers(count: &dyn Fn(usize) -> u64) -> Json {
    AnswerPath::ALL.iter().fold(Json::obj(), |j, p| j.with(p.as_str(), count(p.index())))
}

/// Nanoseconds by name as milliseconds.
fn totals(names: &[&str], ns: &dyn Fn(usize) -> u64) -> Json {
    names.iter().enumerate().fold(Json::obj(), |j, (i, name)| j.with(name, (ns(i) as f64 / 1000.0).round() / 1000.0))
}

/// Engine declines by reason since `before` was taken, the most frequent first.
fn declines(now: &HashMap<String, u64>, before: &HashMap<String, u64>) -> Json {
    let mut rows: Vec<(&str, u64)> =
        now.iter().map(|(k, n)| (k.as_str(), n - before.get(k).copied().unwrap_or(0))).filter(|(_, n)| *n > 0).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    rows.into_iter().fold(Json::obj(), |j, (k, n)| j.with(k, n))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Whether `output` contains the text of an entry of `lean_path`.
fn names_search_path(output: &[u8], lean_path: &str) -> bool {
    lean_path
        .split(':')
        .filter(|e| !e.is_empty() && e.len() <= output.len())
        .any(|e| output.windows(e.len()).any(|w| w == e.as_bytes()))
}

/// Checks whose own growth is at least this share of the fastest one's count as growing alike.
const CLOSE_RATES: f64 = 0.8;
/// Growth slower than this (bytes per second) is no growth.
const GROWING_BYTES_S: f64 = 50.0 * 1048576.0;
/// Growth is measured over this many seconds: a step in the figures leaves it after this long.
const RATE_WINDOW_S: f64 = 1.5;
/// The memory policy chooses its next victim at least this often while the footprint is over a limit
/// (`relieve`): the last one still stopping no longer holds the choice back after this long.
const REASSESS: Duration = Duration::from_secs(2);
/// Past the abort limit the server leaves only beyond this margin (`abort_margin`): at most this, and
/// half of what the machine has over the abort limit.
const ABORT_MARGIN_MAX: u64 = 4 << 30;
/// The stop path's latency before any is measured (`stop_latency`), seconds: cancel to the check's end.
const STOP_LATENCY_INIT_S: f64 = 5.0;
/// The most `stop_latency` counts on (rc9g/rc9h: a mean of 15.2 s, inflated by slow teardowns of given-up
/// checks, made a burst of 2.4 GB/s project 37 GB).
const STOP_LATENCY_MAX_S: f64 = 5.0;
/// With nothing running over the idle limit, the engine is asked to let go of memory (states, pending
/// reclaims) and given this long before the allocator's trim and, failing that, a restart.
const IDLE_RELEASE_WAIT: Duration = Duration::from_secs(2);
/// ... and while its release has not finished (`Engine::releasing`), up to this long: one thread frees
/// what the release dropped, and the footprint shows it only then (local, 110 small headers at
/// concurrency 4: the restart came 2.4 s after the request, before the release had logged its end; with
/// this wait one release took 9.9 s and took the allocator's live bytes from 6198 MB to 980 MB).
const RELEASE_DONE_WAIT: Duration = Duration::from_secs(60);
/// A given-up check whose threads hold at least this at a memory exit drove it (`memory_drivers`).
const DRIVER_GIVEN_UP_BYTES: u64 = 256 << 20;
/// A running check that does not grow is stopped for memory as "the largest" only when its own figure
/// is at least this and at least `1/VICTIM_SHARE` of the footprint: one that holds less gives nothing
/// back, and a check with no figure is never the largest (rc9i soak, lf-bench-9: four checks of
/// native_decide files, 5-6 MB live each by the allocator's count, stopped "at 0.0 GB" again and again
/// beside a solo-lane check that held 38-51 GB). With none such, nothing is cut on a guess: the engine
/// lets go of memory and runs its reclaims, and the unattributed bytes are logged (`no_victim`).
const VICTIM_MIN_BYTES: u64 = 256 << 20;
const VICTIM_SHARE: u64 = 64;
/// At most one `no_victim` line per this.
const NO_VICTIM_LOG_EVERY: Duration = Duration::from_secs(10);
/// An exit with no check running waits at most this long for the reclaims queued for given-up checks
/// (`released_for_exit`).
const RECLAIM_EXIT_WAIT: Duration = Duration::from_secs(30);
/// What a check reserves at the least (`Sched::granted`): a new check, or one whose earlier runs
/// needed less; at most the room under the hard limit over twice the concurrency.
const DEFAULT_RESERVE: u64 = 1 << 30;
/// A check's reservation is what its earlier runs needed (`Flight::need`) times this.
const RESERVE_FACTOR: f64 = 1.1;

/// A cut check's tag stays counted (`Sched::ending`) while it holds at least this.
const ENDING_FLOOR: u64 = 16 << 20;

/// The growth of a figure sampled at the memory polls: the change over the last `RATE_WINDOW_S`, or
/// since the first sample while there is less history (0 until two samples are 100 ms apart).
#[derive(Default)]
struct Rate {
    samples: VecDeque<(Instant, u64)>,
    /// The first sample ever noted.
    first: Option<Instant>,
    /// Its window in seconds; 0: `RATE_WINDOW_S`.
    window_s: f64,
}

impl Rate {
    fn window(&self) -> f64 {
        if self.window_s > 0.0 { self.window_s } else { RATE_WINDOW_S }
    }

    fn note(&mut self, now: Instant, v: u64) {
        self.first.get_or_insert(now);
        self.samples.push_back((now, v));
        // keep the newest sample that is at least the window old, as the base
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0).as_secs_f64() >= self.window() {
            self.samples.pop_front();
        }
    }

    fn bytes_s(&self) -> f64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, v0)), Some(&(t1, v1))) => {
                let dt = t1.duration_since(t0).as_secs_f64();
                if dt < 0.1 { 0.0 } else { (v1 as f64 - v0 as f64) / dt }
            }
            _ => 0.0,
        }
    }

    /// The growth sustained over the last `self.window()`: of the least it held. The lowest sample of
    /// the window's newer half less the lowest of its older half, over the time between the halves'
    /// starts. A figure that churns (allocates and frees again and again: live bytes 200 -> 800 -> 200
    /// MB every few polls) does not grow, whichever samples the window's ends fall on; one that grows,
    /// churning or not, does. 0 until there is a whole window of history: what a check (or a server)
    /// builds in its first moments is no sustained rate (rc9e test_teardown: a check that built 357
    /// MB in its first 0.3 s read as 1409 MB/s, "the abort limit (6 GB away) in 8.6 s", and was
    /// stopped; abortfix: checks that took 1.8 GB as they started read as growing by 2.4 GB/s).
    fn sustained_bytes_s(&self) -> f64 {
        let (Some(first), Some(&(t1, _))) = (self.first, self.samples.back()) else { return 0.0 };
        if t1.duration_since(first).as_secs_f64() < self.window() {
            return 0.0;
        }
        let from = t1 - Duration::from_secs_f64(self.window());
        let window: Vec<(Instant, u64)> = self.samples.iter().filter(|(t, _)| *t > from).copied().collect();
        let (Some(&(t0, _)), true) = (window.first(), window.len() >= 2) else { return 0.0 };
        let mid = t0 + t1.duration_since(t0) / 2;
        let split = window.iter().position(|(t, _)| *t >= mid).unwrap_or(window.len() - 1).max(1);
        let low = |w: &[(Instant, u64)]| w.iter().map(|(_, v)| *v).min().unwrap_or(0);
        let (old, new) = (low(&window[..split]), low(&window[split..]));
        let span = window[split].0.duration_since(t0).as_secs_f64();
        if span <= 0.0 {
            return 0.0;
        }
        (new as f64 - old as f64) / span.max(self.window() / 4.0)
    }
}

/// A configured number of seconds as a `Duration` that is safe to add to an `Instant`.
fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(if s.is_finite() { s.clamp(0.0, 1e9) } else { 1e9 })
}

fn worker_main(shared: Arc<Shared>, wid: u64, inbox: Arc<Inbox<Job>>, retired: Arc<AtomicBool>) {
    /// Tells the scheduler that this thread is gone, however it ends.
    struct Notice(Arc<Shared>, u64);
    impl Drop for Notice {
        fn drop(&mut self) {
            self.0.sched.push(Event::WorkerGone { wid: self.1 });
        }
    }
    let _notice = Notice(shared.clone(), wid);
    let mut buf = VecDeque::new();
    loop {
        inbox.drain(&mut buf);
        while let Some(job) = buf.pop_front() {
            let (req, cancel, key, cacheable, deps, isolated) = match job {
                Job::Exit => return,
                Job::Check { req, cancel, key, cacheable, deps, isolated } => (req, cancel, key, cacheable, deps, isolated),
            };
            let t0 = Instant::now();
            let stored = if cacheable { cache::lookup(&shared.layout, &key) } else { Lookup::Miss };
            let result = match stored {
                Lookup::Hit(entry) => WorkResult::Cached(entry),
                _ => match catch_unwind(AssertUnwindSafe(|| {
                    if isolated {
                        shared.engine.check_isolated(&req, &cancel)
                    } else {
                        shared.engine.check(&req, &cancel)
                    }
                })) {
                    Ok(resp) => WorkResult::Response(resp),
                    Err(p) => {
                        let msg = p
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panic".to_string());
                        WorkResult::Panic(msg)
                    }
                },
            };
            let run_ms = ms(t0.elapsed());
            let mut kept_out = KeptOut::default();
            if let (true, WorkResult::Response(r)) = (cacheable, &result) {
                if !r.fallback {
                    if let Some(before) = &deps {
                        let after = catch_unwind(AssertUnwindSafe(|| shared.engine.dependency_fingerprint(&req))).unwrap_or(None);
                        kept_out.deps_changed = after.as_deref() != Some(&**before);
                    }
                    kept_out.names_path = names_search_path(&r.stdout, req.env_var("LEAN_PATH").unwrap_or(""));
                }
                kept_out.process_state = r.stats_json.contains("\"processState\":true");
            }
            shared.sched.push(Event::Done { wid, id: req.id, result, run_ms, kept_out });
            if retired.load(SeqCst) {
                return;
            }
        }
        inbox.park(None);
    }
}

impl Sched {
    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Submit { key, req, slot, cacheable, deps, warm, suspect } => self.submit(key, req, slot, cacheable, deps, warm, suspect),
            Event::Leave { slot } => self.leave(slot),
            Event::Done { wid, id, result, run_ms, kept_out } => self.done(wid, id, result, run_ms, kept_out),
            Event::WorkerGone { wid } => self.worker_gone(wid),
            Event::Stored { key } => {
                self.recent.remove(&key);
            }
            Event::Status { reply, reset } => {
                reply.fill(self.status().to_string());
                if reset {
                    let c = &self.shared.counters;
                    self.mark = Mark {
                        at: Instant::now(),
                        requests: c.requests.load(Relaxed),
                        uncacheable: c.uncacheable.load(Relaxed),
                        answers: std::array::from_fn(|i| c.answers[i].load(Relaxed)),
                        declines: self.declines.clone(),
                        hold_ns: self.hold_ns,
                        pre_ns: std::array::from_fn(|i| c.pre_ns[i].load(Relaxed)),
                    };
                }
            }
            Event::Cancel { id, reply } => {
                let ok = self.cancel_flight(id, Why::Api);
                reply.fill(Json::obj().with("cancelled", ok).with("id", id).to_string());
            }
            Event::Shed { reply } => {
                let cause = format!("shed request at footprint {} MB", self.shared.footprint_bytes.load(Relaxed) >> 20);
                let victim = self.shed(self.shared.shed_victim, Why::Shed, &cause);
                reply.fill(Json::obj().with("shed", victim).to_string());
            }
            Event::QuarantineClear { reply } => {
                let cleared = self.quarantine.clear();
                self.save_quarantine();
                self.shared.log(format!("the quarantine was cleared (files: {cleared})"));
                reply.fill(Json::obj().with("cleared", cleared).to_string());
            }
            Event::Shutdown { reply } => {
                self.begin_shutdown();
                if let Some(r) = reply {
                    r.fill(Json::obj().with("shutdown", true).to_string());
                }
            }
        }
    }

    /// An answer without a verdict, for a request that has no running check (or whose check ended).
    fn no_verdict(&self, id: u64, kind: OutcomeKind, path: AnswerPath, exit_code: i32, reason: String) -> Arc<Outcome> {
        Arc::new(Outcome {
            kind,
            exit_code,
            stdout: Arc::default(),
            stats_json: String::new(),
            path,
            reason,
            check_id: id,
            queue_ms: 0.0,
            run_ms: 0.0,
            hold: Holds::default(),
            mem: None,
            mem_thread: None,
            mem_peak_limit: None,
            events: 0,
            attach: None,
        })
    }

    /// "Send the request again": the client waits for this server, or the next one, to take it.
    fn retry(&self, id: u64, reason: &str) -> Arc<Outcome> {
        self.no_verdict(id, OutcomeKind::Retry, AnswerPath::Retry, 0, reason.to_string())
    }

    /// The answer for a request whose bytes are in quarantine.
    fn quarantined(&mut self, req: &CheckRequest) -> Option<Arc<Outcome>> {
        // The usual case costs nothing: the file is hashed only while there is an entry to find.
        if self.quarantine.is_empty() {
            return None;
        }
        let e = self.quarantine.hit(&Key::of_contents(&req.contents), platform::now_ms())?;
        let (reason, first, kind) = (e.reason(), e.hits == 1, e.kind);
        // the culprit of the memory limits: the same words as its first answer
        let culprit = (kind == Kind::Memory && e.detail.ends_with(", culprit"))
            .then(|| format!("killed: memory, {} (this file was stopped for memory at {})", e.detail, platform::rfc3339(e.at_ms)));
        let c = &self.shared.counters;
        c.quarantine_hits.fetch_add(1, Relaxed);
        c.killed.fetch_add(1, Relaxed);
        if first {
            self.shared.log(format!("{} is in quarantine ({reason}): answered \"killed\", as every request with these bytes", req.file_name));
        }
        let cfg = &self.shared.cfg;
        if kind == Kind::Stall {
            c.killed.fetch_sub(1, Relaxed);
            c.errors.fetch_add(1, Relaxed);
            let reason = format!("internal error: {reason}; this file could not be checked");
            return Some(self.no_verdict(0, OutcomeKind::Error, AnswerPath::Error, INTERNAL_ERROR, reason));
        }
        let (path, code, what, events) = match kind {
            Kind::Memory => {
                c.memory_killed.fetch_add(1, Relaxed);
                (AnswerPath::Memory, cfg.memory_exit_code, "over the memory limit", MEMORY_KILLED)
            }
            Kind::Time => (AnswerPath::Timeout, cfg.timeout_exit_code, "timeout", 0),
            Kind::Stuck => (AnswerPath::Cancelled, cfg.memory_exit_code, "it did not stop when cancelled", 0),
            Kind::Crash => {
                c.crash_killed.fetch_add(1, Relaxed);
                // the client knows this answer by its words (`proto::CRASHED_REASON`)
                (AnswerPath::Crash, crashlog::CRASH_EXIT, "crashed the server", 0)
            }
            Kind::Stall => unreachable!("answered above"),
        };
        let mut o = self.no_verdict(0, OutcomeKind::Killed, path, code, culprit.unwrap_or_else(|| format!("killed: {what} ({reason})")));
        if let Some(o) = Arc::get_mut(&mut o) {
            o.events = QUARANTINE_HIT | SERVER_KILLED | events;
        }
        Some(o)
    }

    /// Takes the file of a check that was stopped into the quarantine; whether it was not there.
    fn quarantine(&mut self, id: u64, req: &CheckRequest, kind: Kind, detail: String) -> bool {
        let hours = self.shared.cfg.quarantine_hours;
        if !self.quarantine.add_with(Key::of_contents(&req.contents), kind, &req.file_name, detail, platform::now_ms()) {
            return false;
        }
        self.shared.counters.quarantined.fetch_add(1, Relaxed);
        let what = match kind {
            Kind::Memory => "was stopped for memory",
            Kind::Time => "was stopped for time",
            Kind::Stuck => "did not stop when it was cancelled",
            Kind::Crash => "crashed the server",
            Kind::Stall => "stalled the server",
        };
        let answer = if kind == Kind::Stall { "\"internal error\" at once by this release" } else { "\"killed\" at once" };
        self.shared.log(format!(
            "check {id} ({}) {what}: for {hours} h a request with the same bytes is answered {answer}",
            req.file_name
        ));
        self.save_quarantine();
        true
    }

    fn save_quarantine(&self) {
        self.shared.writer.push(WriteOp::Quarantine(self.quarantine.to_json(platform::now_ms(), false).to_string()));
    }

    #[allow(clippy::too_many_arguments)]
    fn submit(&mut self, key: Key, req: CheckRequest, slot: Arc<Slot>, cacheable: bool, deps: Option<Arc<str>>, warm: bool, handed: bool) {
        let (now, took) = self.take_in(key, req, &slot, cacheable, deps, warm, handed);
        let end = took.queued.unwrap_or_else(Instant::now);
        slot.pre_ns[0].store(nanos(end.saturating_duration_since(slot.sent)), Relaxed);
        slot.pre_ns[1].store(nanos(took.unconfirmed), Relaxed);
        slot.pre_ns[2].store(nanos(took.quarantine), Relaxed);
        if let Some(answer) = now {
            slot.reply.fill(answer);
        }
    }

    /// Queues the request, joins it to its running twin, or returns its answer.
    #[allow(clippy::too_many_arguments)]
    fn take_in(&mut self, key: Key, mut req: CheckRequest, slot: &Arc<Slot>, cacheable: bool, deps: Option<Arc<str>>, warm: bool, handed: bool) -> (Option<Answer>, Took) {
        let mut took = Took::default();
        let now = |outcome| Some(Answer { outcome, joined: false });
        if self.leaving {
            return (now(self.retry(0, RESTARTING)), took);
        }
        if self.stop_started.is_some() {
            return (now(self.retry(0, SHUTTING_DOWN)), took);
        }
        if warm && self.capacity == Level::Critical {
            return (now(self.no_verdict(0, OutcomeKind::Error, AnswerPath::Capacity, 0, warm::CRITICAL.into())), took);
        }
        let t = Instant::now();
        if let Some(o) = self.recent.get(&key) {
            self.shared.store_stats.hits.fetch_add(1, Relaxed);
            took.unconfirmed = t.elapsed();
            return (now(o.clone()), took);
        }
        if let Some(id) = self.by_key.get(&key) {
            let fl = self.flights.get_mut(id).expect("by_key and flights agree");
            slot.flight.store(*id, SeqCst);
            slot.running.store(fl.running.is_some(), SeqCst);
            fl.waiters.push(slot.clone());
            fl.joined = true;
            self.shared.counters.joined.fetch_add(1, Relaxed);
            took.unconfirmed = t.elapsed();
            return (None, took);
        }
        let t2 = Instant::now();
        took.unconfirmed = t2.duration_since(t);
        let hit = self.quarantined(&req);
        took.quarantine = t2.elapsed();
        if let Some(hit) = hit {
            return (now(hit), took);
        }
        if !warm && self.queue.len() >= self.shared.cfg.max_queue {
            return (now(self.retry(0, "the queue is full")), took);
        }
        let id = self.next_id;
        self.next_id += 1;
        req.id = id;
        slot.flight.store(id, SeqCst);
        let submitted = Instant::now();
        took.queued = Some(submitted);
        let suspect_peak = if warm { None } else { self.crash.suspect_peak(&req.contents).or(handed.then_some(0)) };
        let suspect = suspect_peak.is_some();
        let memory_suspect = (!warm).then(|| self.crash.memory_suspect(&req.contents)).flatten();
        // in flight or waiting at `MEMORY_KILL_STRIKES` memory exits before: answered "killed" for
        // memory once, instead of a run toward another exit (a restart loop)
        if let Some((strikes, peak)) = memory_suspect.filter(|(n, _)| *n >= crashlog::MEMORY_KILL_STRIKES) {
            self.crash.forget_memory_suspect(&req.contents);
            let c = &self.shared.counters;
            c.killed.fetch_add(1, Relaxed);
            c.memory_killed.fetch_add(1, Relaxed);
            self.shared.log(format!(
                "{} was in flight or waiting at {strikes} memory exits of the server: answered \"killed\" for memory, once (its strikes are cleared)",
                req.file_name
            ));
            let reason = format!("killed: memory, {}, in flight at {strikes} memory exits of the server", gb_text(peak));
            let mut o = self.no_verdict(0, OutcomeKind::Killed, AnswerPath::Memory, self.shared.cfg.memory_exit_code, reason);
            if let Some(o) = Arc::get_mut(&mut o) {
                o.events = SERVER_KILLED | MEMORY_KILLED;
            }
            return (now(o), took);
        }
        // in flight at memory exits before: staged, alone at the second
        let (lane, peak, staged) = match memory_suspect {
            Some((strikes, peak)) if strikes >= 2 => (Lane::Solo, peak, true),
            Some((_, peak)) => (Lane::Heavy, peak, true),
            // timed out before in this server: the heavy lane as a precaution
            None if !warm && !self.timed_out.is_empty() && self.timed_out.contains(&Key::of_contents(&req.contents)) => {
                self.shared.log(format!("{} timed out before in this server: it runs in the heavy lane", req.file_name));
                (Lane::Heavy, 0, false)
            }
            None => (Lane::Shared, 0, false),
        };
        self.flights.insert(
            id,
            Flight {
                key,
                cacheable,
                req: Arc::new(req),
                cancel: CancelToken::new(),
                deps,
                warm,
                waiters: vec![slot.clone()],
                joined: false,
                submitted,
                running: None,
                hold: Holds::default(),
                held_by: self.held_by,
                held_since: submitted,
                mem: None,
                mem_poll: None,
                mem_raw: None,
                thread: None,
                touched: None,
                floor: None,
                events: 0,
                attempt: 1,
                isolated: suspect,
                held_for: None,
                suspect,
                suspect_peak: suspect_peak.unwrap_or(0),
                still_since: None,
                thread_rate: Rate::default(),
                lane,
                peak,
                staged,
                ran_before: slot.ran_before,
                to_solo: false,
                mem_stops: 0,
                need: peak,
                queued_at: None,
                thread_peak: 0,
                stop_at: 0,
            },
        );
        self.by_key.insert(key, id);
        if warm {
            self.warm_queue.push_back(id);
        } else {
            self.enqueue(id);
            self.progress(id, "admitted");
        }
        self.dispatch();
        (None, took)
    }

    /// What keeps a queued check from starting now, as an index of `HOLDS`.
    fn queue_hold(&self) -> usize {
        if self.leaving || self.stop_started.is_some() {
            return HOLD_RESTART;
        }
        match self.admission_hold() {
            Some(why) => HOLDS.iter().position(|h| *h == why).unwrap_or(HOLD_OTHER),
            None if self.idle.is_empty() => HOLD_SLOT,
            None => HOLD_OTHER,
        }
    }

    /// When what keeps the queue from moving has changed, charges each queued check the time since
    /// the last change. Called after every event and every tick, the only times it can change.
    fn note_holds(&mut self, now: Instant) {
        let why = self.queue_hold();
        if why == self.held_by {
            return;
        }
        self.held_by = why;
        for fl in self.flights.values_mut().filter(|fl| fl.running.is_none()) {
            fl.charge_hold(now);
            fl.held_by = why;
        }
    }

    /// A check leaves the queue: its last stretch is charged, and a client's counts in `status`.
    fn end_hold(&mut self, id: u64, now: Instant) {
        let Some(fl) = self.flights.get_mut(&id) else { return };
        fl.charge_hold(now);
        if !fl.warm {
            for (total, d) in self.hold_ns.iter_mut().zip(fl.hold) {
                *total += nanos(d);
            }
        }
    }

    /// Whether the machine's capacity level keeps new checks from starting.
    fn capacity_holds(&self) -> bool {
        self.capacity == Level::Critical || (self.capacity == Level::High && self.shared.cfg.capacity_hold_high)
    }

    /// Why nothing new may start right now, if so.
    fn admission_hold(&self) -> Option<&'static str> {
        if self.capacity_holds() {
            return Some("capacity");
        }
        if self.drain.is_some() {
            return Some("draining");
        }
        let cfg = &self.shared.cfg;
        let footprint = self.shared.footprint_bytes.load(Relaxed);
        // The moment to leave without losing a check: it is not given away to the next request, which
        // waits for the next sample of the footprint or for the next server.
        if self.over_idle_limit(footprint) {
            return Some("memory");
        }
        if cfg.memory_hard_bytes > 0 && footprint > cfg.memory_hard_bytes {
            return Some("memory");
        }
        // A server that leaves when memory is held with nothing running starts nothing in that state.
        // Otherwise one check is always allowed, so that a soft limit below the idle footprint cannot
        // stop the server.
        let leaves_when_idle = cfg.memory_drain_s > 0.0 && cfg.memory_idle_exit_s > 0.0;
        // What checks tearing down hold is on its way back: not counted at the soft limit (the hard limit
        // counts all of it).
        let counted = footprint.saturating_sub(self.tearing_bytes);
        // ... but never with requests waiting: one runs (`escalate`)
        // With the allocator's count per check, the soft limit holds back only what would take the
        // footprint near the hard limit: under it, new checks start while every reservation fits under
        // the hard limit (`fits_reservations`), and heavy and solo checks still answer to the soft limit
        // (`heavy_fits`, `solo_fits`). l2s-lean-3 (0.2.0-rc9n, soft 20 GB): one 20 GB check held the
        // soft limit for 4 min and 5 s checks waited 235-319 s.
        let reserved_ok = self.shared.live_bytes.is_some()
            && cfg.memory_hard_bytes > 0
            && counted.saturating_add(DEFAULT_RESERVE) <= cfg.memory_hard_bytes;
        if cfg.memory_soft_bytes > 0
            && counted > cfg.memory_soft_bytes
            && !(reserved_ok && self.busy())
            && (self.busy() || (leaves_when_idle && !self.requests_waiting()))
        {
            return Some("memory");
        }
        // a suspect of a crash runs alone: it waits for the running checks, and nothing starts beside it
        if self.crash.solo_blocks() || (self.busy() && self.queued_suspect().is_some()) {
            return Some("crash_solo");
        }
        None
    }

    /// The queued suspect of a crash that held the least at it, the oldest among equals (by position).
    fn queued_suspect(&self) -> Option<usize> {
        // the smallest at the crash first (rc9k), the oldest among equals
        self.queue
            .iter()
            .enumerate()
            .filter_map(|(i, id)| self.flights.get(id).filter(|fl| fl.suspect).map(|fl| (fl.suspect_peak, i)))
            .min()
            .map(|(_, i)| i)
    }

    /// Whether this is a server that should leave if it stays as it is: no check is running, and it
    /// holds more than `memory_idle_restart_gb` after having run checks.
    fn over_idle_limit(&self, footprint: u64) -> bool {
        let limit = self.idle_limit();
        // what checks tearing down hold comes back without a fresh process (`tearing_down`)
        limit > 0 && footprint.saturating_sub(self.tearing_bytes) > limit && self.ran_a_check && !self.busy()
    }

    /// `memory_idle_restart_gb`, but at least a quarter over what the warm-up holds (`warm_base`): a fresh
    /// server holds that again once warm. Production rc9n, l2s-lean-3: idle limit 15 GB, warm-up of 6
    /// headers; three idle restarts in 6 minutes, each throwing the warm state away to rebuild it.
    fn idle_limit(&self) -> u64 {
        let limit = self.shared.cfg.memory_idle_restart_bytes;
        if limit == 0 { 0 } else { limit.max(self.warm_base.saturating_add(self.warm_base / 4)) }
    }

    /// Whether requests wait for a run: queued, or held for another run after a stop for memory
    /// (`run_again`).
    fn requests_waiting(&self) -> bool {
        !self.queue.is_empty() || self.flights.values().any(|fl| fl.running.is_none() && fl.held_for.is_some())
    }

    /// Whether any check thread is inside an engine call (including cancelled ones that have not
    /// returned yet).
    fn busy(&self) -> bool {
        self.workers.values().any(|w| w.busy.is_some())
    }

    /// FIFO admission: the oldest queued check gets the next free worker.
    fn dispatch(&mut self) {
        self.note_solo_wait(Instant::now());
        while !self.queue.is_empty() {
            if self.idle.is_empty() || self.admission_hold().is_some() {
                break;
            }
            let pick = match self.queued_suspect() {
                Some(i) => Some((i, true)),
                None => self.next_admissible().map(|i| (i, false)),
            };
            let Some((i, crash_solo)) = pick else { break };
            let Some(wid) = self.idle.pop() else { break };
            let id = self.queue.remove(i).unwrap();
            if crash_solo {
                self.crash.begin_solo(id, Instant::now());
            }
            self.start(id, wid);
            self.ran_a_check = true;
        }
        self.note_solo_wait(Instant::now());
        // A header of the warm-up gets a thread of its own, so that it never has the thread a client's
        // check could have, and it starts only while no client's check waits.
        while self.queue.is_empty() && !self.warm_queue.is_empty() && self.admission_hold().is_none() {
            let id = self.warm_queue.pop_front().unwrap();
            match self.spawn_worker(true) {
                Some(wid) => self.start(id, wid),
                None => {
                    if let Some(fl) = self.flights.remove(&id) {
                        self.by_key.remove(&fl.key);
                        let o = self.no_verdict(id, OutcomeKind::Error, AnswerPath::Error, 0, "no thread could be started for it".into());
                        self.answer(fl.waiters, o);
                    }
                }
            }
        }
    }

    /// The oldest queued check its lane lets start now: the shared lane always; the heavy lane while
    /// the measured peaks fit (`heavy_fits`) and no solo check has waited for memory longer than
    /// `SOLO_WAIT_BOUND`; the solo lane when no other solo check runs and the footprint plus its
    /// reservation fit under the soft limit (`solo_fits`). A waiting solo check holds back heavy work
    /// only after the bound, and small checks never: no lane stops admission while memory is far
    /// under the limit.
    ///
    /// Retries (`is_retry`) are queued ahead of new work, the least time left first (`enqueue`). One
    /// that its lane keeps waiting `RETRY_HOLD` holds back new work behind it, so that memory comes
    /// free for it; one that has waited `RETRY_FORCE` starts whatever its lane says (still under the
    /// admission hold: the soft and hard limits), a single one at a time in the solo lane. rc9/rc9b
    /// soaks: requeued heavy-lane runs never fitted beside the new checks that kept starting, and
    /// waited until their clients' deadlines (51 of 54 timeouts where stock answered).
    fn next_admissible(&mut self) -> Option<usize> {
        let solo_overdue = self.solo_wait.is_some_and(|(since, _)| since.elapsed() >= SOLO_WAIT_BOUND);
        let now = Instant::now();
        let mut held_back = false;
        let mut held_retries = false;
        let mut forced = None;
        let mut pick = None;
        for (i, id) in self.queue.iter().enumerate() {
            let Some(fl) = self.flights.get(id) else { return Some(i) };
            let retry = is_retry(fl);
            if (held_back && !retry) || (held_retries && retry) {
                continue;
            }
            // every check's reservation and its own fit under the hard limit (`fits_reservations`)
            let fits = self.fits_reservations(fl);
            let admits = fits
                && match fl.lane {
                    Lane::Shared => true,
                    Lane::Heavy => !solo_overdue && self.heavy_fits(fl),
                    Lane::Solo => self.solo_running.is_none() && self.solo_fits(fl),
                };
            if admits {
                pick = Some(i);
                break;
            }
            if retry {
                let waited = fl.queued_at.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                // Not one that can start only with no heavy work beside it (`alone_only`): forced
                // beside others, it was cut at the abort limit again and again (rc9o, lf-bench-3b:
                // 2e76aedcb693, 7 cuts in 8 attempts, each started beside 4-5 checks).
                if waited >= RETRY_FORCE && fits && !self.alone_only(fl) && (fl.lane != Lane::Solo || self.solo_running.is_none()) {
                    forced = Some((i, *id, waited));
                    pick = Some(i);
                    break;
                }
                // Holding new work back frees nothing for a retry that waits on other retries or
                // heavy/solo checks (rc9l, lf-bench-7: 9025d7814e48, a new 1 GiB check, waited
                // 1,672 s behind two heavy retries that waited on a running heavy retry's
                // reservation, at a 13 GB footprint under a 38.6 GB soft limit): only a retry that
                // new work keeps out (`waits_on_new_work`) holds it back.
                if waited >= RETRY_HOLD && self.waits_on_new_work(fl) {
                    held_back = true;
                }
                // One that cannot start beside heavy work (`alone_only`) is queued after the other
                // retries (`enqueue`); once it has waited, the retries queued after it (as large)
                // wait too, so that heavy work drains; new work still starts beside it while the
                // reservations fit (`solo_fits`).
                if waited >= RETRY_HOLD && self.alone_only(fl) {
                    held_retries = true;
                }
            }
        }
        if let Some((_, id, waited)) = forced {
            if let Some(fl) = self.flights.get(&id) {
                self.shared.log(format!(
                    "check {id} ({}), a retry, has waited {:.0} s for room in the {} lane: it starts now (need {}, footprint {} MB)",
                    fl.req.file_name,
                    waited.as_secs_f64(),
                    fl.lane.name(),
                    gb_text(fl.need),
                    self.shared.footprint_bytes.load(Relaxed) >> 20
                ));
            }
        }
        pick
    }

    /// Whether a check cannot start beside other retries or heavy work: its lane's need over the soft
    /// limit less the idle footprint.
    fn alone_only(&self, fl: &Flight) -> bool {
        let top = self.admission_top();
        let budget = top.saturating_sub(self.idle_base);
        top > 0
            && match fl.lane {
                Lane::Shared => false,
                Lane::Heavy => fl.need > budget,
                Lane::Solo => self.solo_reserve(fl) > budget || fl.mem_stops > BESIDE_STOPS_MAX,
            }
    }

    /// Whether a queued retry is kept out by new work: it would start (`fits_reservations` and its
    /// lane's test) if the running new checks (shared lane, not retries) were gone. Without the
    /// allocator's count per check, always (the earlier rule).
    fn waits_on_new_work(&self, fl: &Flight) -> bool {
        if self.shared.live_bytes.is_none() {
            return true;
        }
        let is_new = |f: &Flight| f.lane == Lane::Shared && !is_retry(f);
        let running: Vec<&Flight> = self.flights.values().filter(|f| f.running.is_some()).collect();
        if !running.iter().any(|f| is_new(f)) {
            return false;
        }
        let others: Vec<&&Flight> = running.iter().filter(|f| !is_new(f)).collect();
        if others.is_empty() {
            return true;
        }
        let room = self.room();
        if room > 0 {
            let reserved: u64 = others.iter().map(|f| self.reservation(f)).sum();
            let held = self.stopping_bytes() + self.ending_bytes + self.given_up_bytes;
            if reserved.saturating_add(held).saturating_add(self.granted(fl)) > room {
                return false;
            }
        }
        let top = self.admission_top();
        if top == 0 {
            return true;
        }
        let new_bytes: u64 = running.iter().filter(|f| is_new(f)).map(|f| f.thread.unwrap_or(0)).sum();
        let footprint = self.shared.footprint_bytes.load(Relaxed).saturating_sub(new_bytes);
        match fl.lane {
            Lane::Shared => true,
            Lane::Heavy => {
                if footprint.saturating_add(fl.need) > top {
                    return false;
                }
                let heavy: Vec<&&&Flight> = others.iter().filter(|f| f.lane == Lane::Heavy).collect();
                if fl.staged && self.stage > 0 && heavy.iter().filter(|f| f.staged).count() >= self.stage {
                    return false;
                }
                let used: u64 = heavy.iter().map(|f| f.need.max(f.thread.unwrap_or(0))).sum();
                heavy.is_empty() || used.saturating_add(fl.need) <= top.saturating_sub(self.idle_base)
            }
            Lane::Solo => self.solo_running.is_none() && footprint.saturating_add(self.solo_reserve(fl)) <= top,
        }
    }

    /// Puts a check in the queue: a retry (`is_retry`) ahead of every new check, among the retries by
    /// least time left before its deadline (`timeout_s`, which counts its run time before); new work
    /// at the end.
    fn enqueue(&mut self, id: u64) {
        let now = Instant::now();
        let timeout = self.shared.cfg.timeout_s;
        let left = |fl: &Flight| {
            let t = if timeout > 0.0 { timeout } else { 1e9 };
            t - fl.ran_before.as_secs_f64()
        };
        let Some(fl) = self.flights.get_mut(&id) else { return };
        fl.queued_at = Some(now);
        let fl = &*fl;
        if !is_retry(fl) {
            self.queue.push_back(id);
            return;
        }
        // Retries that can start only with no heavy work beside them (`alone_only`) go after the
        // others: holding the retries behind such a one back made a 28 GB heavy retry wait 1,610 s
        // to its deadline behind 47 GB ones (rc9m, lf-bench-7: 9025d7814e48, stock answers in 880 s).
        let mine = left(fl);
        let key = |f: &Flight| (self.alone_only(f), left(f));
        let me = (self.alone_only(&self.flights[&id]), mine);
        let at = self
            .queue
            .iter()
            .position(|q| self.flights.get(q).is_none_or(|f| !is_retry(f) || key(f) > me))
            .unwrap_or(self.queue.len());
        self.queue.insert(at, id);
    }

    /// For a retry (`is_retry`): a line in the log and, for each of its clients, a verdict-log line
    /// (path "progress", not an answer) when it is admitted (queued) and when it starts, so that a
    /// retry that never runs shows where it waited (rc9b: "retry" at a restart, then nothing but
    /// "abandoned" at the client's deadline 23 min later).
    fn progress(&mut self, id: u64, what: &str) {
        // admitted: from `take_in` and `release_retries_now`; started: one that was admitted so (an
        // isolated rerun is not queued by `enqueue`)
        let Some(fl) = self.flights.get(&id).filter(|fl| is_retry(fl) && fl.queued_at.is_some()) else { return };
        let ahead = self.queue.iter().position(|q| *q == id).unwrap_or(0);
        let waited = fl.queued_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
        let reason = match what {
            "admitted" => format!(
                "retry admitted: attempt {}, ran {:.1} s before, {} lane, {ahead} queued ahead of it",
                fl.attempt,
                fl.ran_before.as_secs_f64(),
                fl.lane.name()
            ),
            _ => format!("retry started: attempt {}, ran {:.1} s before, waited {waited:.1} s, {} lane", fl.attempt, fl.ran_before.as_secs_f64(), fl.lane.name()),
        };
        self.shared.log(format!("check {id} ({}): {reason}", fl.req.file_name));
        let o = self.no_verdict(id, OutcomeKind::Retry, AnswerPath::Progress, 0, reason);
        for slot in &fl.waiters {
            slot.interim.push(o.clone());
        }
    }

    /// The memory a solo check is given: its measured need, at most its solo limit.
    fn solo_reserve(&self, fl: &Flight) -> u64 {
        let limit = self.solo_limit_for(fl);
        if limit > 0 { fl.need.min(limit) } else { fl.need }
    }

    /// The solo lane's limit: the hard limit less the idle footprint (the configured limit, if lower).
    /// Nothing beside a solo check holds more than the reservations that fit (`fits_reservations`), so
    /// it does not depend on what runs beside it (rc9k lowered it by the shared lane's holdings:
    /// f2316af3b8cf, stock's peak 33.2 GB, got 28 GB).
    fn solo_limit_now(&self) -> u64 {
        let configured = self.shared.cfg.solo_limit(self.idle_base);
        let hard = self.shared.cfg.memory_hard_bytes;
        if hard == 0 {
            return configured;
        }
        let room = hard.saturating_sub(self.idle_base).max(1);
        if configured == 0 { room } else { configured.min(room) }
    }

    /// `solo_limit_now` for this check: never under what its earlier runs were seen to hold
    /// (`Flight::peak`) while that fits under the abort limit less the idle footprint.
    fn solo_limit_for(&self, fl: &Flight) -> u64 {
        let base = self.solo_limit_now();
        let cfg = &self.shared.cfg;
        let top = if cfg.memory_abort_bytes > 0 { cfg.memory_abort_bytes } else { cfg.memory_hard_bytes };
        if base > 0 && fl.peak > base && fl.peak <= top.saturating_sub(self.idle_base) {
            fl.peak
        } else {
            base
        }
    }

    /// The room checks have: the hard limit less the idle footprint (0: no hard limit).
    fn room(&self) -> u64 {
        let hard = self.shared.cfg.memory_hard_bytes;
        if hard == 0 { 0 } else { hard.saturating_sub(self.idle_base).max(1) }
    }

    /// What a check was granted at its start: what its earlier runs needed (`Flight::need`, its peak
    /// when it was stopped, twice that when it was growing) times `RESERVE_FACTOR`, at least
    /// `DEFAULT_RESERVE`, at most the room.
    fn granted(&self, fl: &Flight) -> u64 {
        let room = self.room();
        // the default, at most a share of the room that lets every thread have it twice over
        let default = match room {
            0 => DEFAULT_RESERVE,
            room => DEFAULT_RESERVE.min(room / (2 * self.shared.cfg.concurrency.max(1) as u64)),
        };
        let g = ((fl.need as f64 * RESERVE_FACTOR) as u64).max(default);
        // at most the room less the default for every other thread: a check that needs the machine
        // still lets small new checks run beside it (the hard limit's victims are the newest over
        // their grants)
        let others = default.saturating_mul(self.shared.cfg.concurrency.saturating_sub(1) as u64);
        if room == 0 { g } else { g.min(room.saturating_sub(others).max(room / 2)) }
    }

    /// A running check's reservation: what it was granted, or its own figure if more.
    fn reservation(&self, fl: &Flight) -> u64 {
        self.granted(fl).max(fl.thread.unwrap_or(0))
    }

    /// Whether `fl` may start beside what runs: the reservations of the running checks, what checks
    /// being stopped, cut and given up still hold, and what `fl` is granted, fit in the room under the
    /// hard limit. Progress-preserving: a check admitted with its reservation is not crowded out by
    /// newcomers, which wait instead (rc9k, lf-bench-3b: 92ea48271bf6 and fa81dd9dc4ca were cut again
    /// and again at the hard limit while small checks kept starting). With nothing running, one starts.
    /// Only with the allocator's exact count per check (`Shared::live_bytes`): touched pages are no
    /// reservation.
    fn fits_reservations(&self, fl: &Flight) -> bool {
        let room = self.room();
        if room == 0 || !self.busy() || self.shared.live_bytes.is_none() {
            return true;
        }
        let reserved: u64 = self.flights.values().filter(|f| f.running.is_some()).map(|f| self.reservation(f)).sum();
        let held = self.stopping_bytes() + self.ending_bytes + self.given_up_bytes;
        reserved.saturating_add(held).saturating_add(self.granted(fl)) <= room
    }

    /// A check stopped at its own limit has ended: how far it went past its figure at the cancel, logged
    /// (the overshoot the soaks measure), and its time to stop growing noted (`growth_stop_s`).
    fn end_overshoot(&mut self, id: u64) {
        let Some(o) = self.overshoots.remove(&id) else { return };
        let grew = o.most.saturating_sub(o.at_cancel);
        let mut line = format!(
            "check {id} ({}): stopped at its own limit of {} holding {}, growing by {:.0} MB/s; it went on to {} ({} more, {} the limit) and ended {:.1} s after its cancel",
            o.file,
            gb_text(o.limit),
            gb_text(o.at_cancel),
            o.rate / (1u64 << 20) as f64,
            gb_text(o.most),
            mb_text(Some(grew)),
            if o.most > o.limit { "past" } else { "within" },
            o.at.elapsed().as_secs_f64()
        );
        if o.rate >= GROWING_BYTES_S {
            let took = (grew as f64 / o.rate).clamp(GROWTH_STOP_MIN_S, GROWTH_STOP_MAX_S);
            if self.growth_stops.len() >= 16 {
                self.growth_stops.pop_front();
            }
            self.growth_stops.push_back(took);
            let mut v: Vec<f64> = self.growth_stops.iter().copied().collect();
            v.sort_by(f64::total_cmp);
            self.growth_stop_s = v[v.len() / 2];
            line.push_str(&format!("; time to stop growing {took:.2} s, median {:.2} s", self.growth_stop_s));
        }
        self.shared.log(line);
    }

    /// Whether the memory is near a limit (`NEAR_LIMIT_POLL`): a running check at three quarters of its
    /// lane's limit, or the footprint within 4 GiB of the hard limit.
    fn near_limit(&self) -> bool {
        let hard = self.shared.cfg.memory_hard_bytes;
        if hard > 0 && self.shared.footprint_bytes.load(Relaxed).saturating_add(4 << 30) >= hard {
            return true;
        }
        let shared_limit = self.check_limit();
        self.flights.values().filter(|fl| fl.running.is_some()).any(|fl| {
            let limit = if fl.lane == Lane::Solo { self.solo_limit_for(fl) } else { shared_limit };
            limit > 0 && fl.thread.is_some_and(|t| t >= limit / 4 * 3)
        })
    }

    /// The limit admission keeps the footprint under: the soft one, else the hard one (0: none).
    fn admission_top(&self) -> u64 {
        let cfg = &self.shared.cfg;
        if cfg.memory_soft_bytes > 0 { cfg.memory_soft_bytes } else { cfg.memory_hard_bytes }
    }

    /// Whether a queued solo check may start now: the footprint and its reservation fit under the
    /// soft limit, or nothing else runs.
    fn solo_fits(&self, fl: &Flight) -> bool {
        let top = self.admission_top();
        let footprint = self.shared.footprint_bytes.load(Relaxed);
        if !self.busy() || top == 0 || footprint.saturating_add(self.solo_reserve(fl)) <= top {
            return true;
        }
        // Beside new checks only (shared lane, not retries), whose reservations are small and fit
        // with its own (`fits_reservations`): waiting for the machine to empty starved it while new
        // checks kept arriving (rc9l, lf-bench-9).
        // Not after BESIDE_STOPS_MAX stops for memory: such a check waits for an empty machine
        // (rc9n, lf-bench-2: 3ae660759e9b, which stock's watchdog kills, was cut 11 times at the
        // abort limit beside new checks over 30 min, the footprint at the abort edge all along).
        self.shared.live_bytes.is_some()
            && fl.mem_stops <= BESIDE_STOPS_MAX
            && self.flights.values().filter(|f| f.running.is_some()).all(|f| f.lane == Lane::Shared && !is_retry(f))
            && self.fits_reservations(fl)
    }

    /// Notes when a queued solo check began to wait, and why (for status and `next_admissible`).
    fn note_solo_wait(&mut self, now: Instant) {
        let waiting = self.queue.iter().filter_map(|id| self.flights.get(id)).find(|fl| fl.lane == Lane::Solo);
        let why = match waiting {
            None => None,
            Some(_) if self.solo_running.is_some() => Some("another solo check runs"),
            Some(fl) if !self.solo_fits(fl) => Some("memory: footprint and its reservation over the soft limit"),
            Some(_) => Some("no free thread"),
        };
        self.solo_wait = match (why, self.solo_wait) {
            (None, _) => None,
            (Some(w), Some((since, _))) => Some((since, w)),
            (Some(w), None) => Some((now, w)),
        };
    }

    /// Whether a heavy check may start now: the footprint as it is plus its need fit under the soft
    /// limit (the hard one), or nothing else runs, as for the solo lane: whatever holds the memory,
    /// a shared-lane check that grew too, counts. Beside other heavy checks, also while their needs
    /// (`Flight::need`) and its own sum to at most that limit less the idle footprint; those of a
    /// memory exit before (`staged`) at most `stage` at a time.
    fn heavy_fits(&self, fl: &Flight) -> bool {
        let heavy: Vec<&Flight> = self.flights.values().filter(|f| f.running.is_some() && f.lane == Lane::Heavy).collect();
        if fl.staged && self.stage > 0 && heavy.iter().filter(|f| f.staged).count() >= self.stage {
            return false;
        }
        let cfg = &self.shared.cfg;
        let top = if cfg.memory_soft_bytes > 0 { cfg.memory_soft_bytes } else { cfg.memory_hard_bytes };
        if top == 0 {
            return true;
        }
        let footprint = self.shared.footprint_bytes.load(Relaxed);
        if self.busy() && footprint.saturating_add(fl.need) > top {
            return false;
        }
        if heavy.is_empty() {
            return true;
        }
        let budget = top.saturating_sub(self.idle_base);
        let used: u64 = heavy.iter().map(|f| f.need.max(f.thread.unwrap_or(0))).sum();
        used.saturating_add(fl.need) <= budget
    }

    fn start(&mut self, id: u64, wid: u64) {
        let now = Instant::now();
        self.progress(id, "started");
        let shared_limit = self.check_limit();
        let (solo_limit, granted) = self.flights.get(&id).map_or((0, 0), |fl| (self.solo_limit_for(fl), self.granted(fl)));
        if let Some(fl) = self.flights.get_mut(&id) {
            fl.stop_at = if fl.lane == Lane::Solo { solo_limit } else { shared_limit };
        }
        self.end_hold(id, now);
        if self.shared.live_bytes.is_some() {
            self.live_tags.insert(id);
        }
        let fl = self.flights.get_mut(&id).expect("queued checks are in flight");
        fl.running = Some((wid, now));
        for slot in &fl.waiters {
            slot.running.store(true, SeqCst);
        }
        let ran_before = fl.ran_before;
        let lane = fl.lane;
        fl.events |= match lane {
            Lane::Shared => 0,
            Lane::Heavy => HEAVY,
            Lane::Solo => SOLO,
        };
        self.crash.begin(id, &fl.req.contents, &fl.req.file_name, lane == Lane::Solo);
        if lane == Lane::Solo {
            self.solo_running = Some(id);
            let limit = solo_limit;
            self.shared.log(format!(
                "check {id} ({}) runs in the solo lane (limit {}, {} reserved; others start while every reservation fits under the hard limit)",
                fl.req.file_name,
                if limit > 0 { gb_text(limit) } else { "none".into() },
                gb_text(granted)
            ));
        }
        let w = self.workers.get_mut(&wid).expect("the worker exists");
        w.busy = Some(Busy { id, file: fl.req.file_name.clone(), req: fl.req.clone(), started: now, ran_before, cancelled_at: None, why: None, spared: false, held: None, answered: None, footprint_at_cancel: 0 });
        w.inbox.push(Job::Check {
            req: fl.req.clone(),
            cancel: fl.cancel.clone(),
            key: fl.key,
            cacheable: fl.cacheable,
            deps: fl.deps.clone(),
            isolated: fl.isolated,
        });
    }

    fn leave(&mut self, slot: Arc<Slot>) {
        let id = slot.flight.load(SeqCst);
        let Some(fl) = self.flights.get_mut(&id) else { return };
        fl.waiters.retain(|s| !Arc::ptr_eq(s, &slot));
        if fl.waiters.is_empty() {
            self.cancel_flight(id, Why::Unwanted);
        }
    }

    /// Takes the check out of the in-flight table and answers its waiters. A queued check simply
    /// disappears; a running one is asked to stop and its worker stays occupied until the engine returns.
    /// `Why::MemoryRetry`: the waiters are not answered; the check is held for another run (`hold_retry`).
    fn cancel_flight(&mut self, id: u64, why: Why) -> bool {
        let now = Instant::now();
        if self.flights.get(&id).is_some_and(|fl| fl.running.is_none()) {
            self.end_hold(id, now);
        }
        let Some(fl) = self.flights.remove(&id) else { return false };
        self.by_key.remove(&fl.key);
        if fl.running.is_some() && self.shared.live_bytes.is_some() {
            self.ending.insert(id, now);
        }
        // A header of the warm-up has no client to wait for another run.
        let why = if fl.warm && matches!(why, Why::MemoryRetry) { Why::MemoryWarm } else { why };
        let memory = matches!(why, Why::Memory(_) | Why::MemoryWarm | Why::MemoryRetry);
        let mut run_ms = 0.0;
        let queue_ms;
        let mut held = None;
        match fl.running {
            None => {
                self.queue.retain(|x| *x != id);
                self.warm_queue.retain(|x| *x != id);
                queue_ms = ms(now.duration_since(fl.submitted));
            }
            Some((wid, started)) => {
                fl.cancel.cancel();
                if memory {
                    let engine = self.shared.engine.clone();
                    held = catch_unwind(AssertUnwindSafe(|| engine.check_memory(id))).unwrap_or(None);
                }
                if let Some(b) = self.workers.get_mut(&wid).and_then(|w| w.busy.as_mut()) {
                    b.cancelled_at = Some(now);
                    b.why = Some(why);
                    // its own threads' figure where the host counts by thread: the engine's is the
                    // growth of the whole process
                    let own = if self.shared.live_bytes.is_some() { fl.thread } else { fl.touched };
                    b.held = own.or(held).or(fl.thread).map(|m| (m, m));
                    b.footprint_at_cancel = self.shared.footprint_bytes.load(Relaxed);
                }
                queue_ms = ms(started.duration_since(fl.submitted));
                run_ms = ms(now.duration_since(started));
            }
        }
        let figures = memory_detail(held.or(fl.mem.map(|m| m.0)), fl.thread);
        let held_thread = fl.thread.unwrap_or(0).max(fl.peak);
        let quarantined = match why {
            Why::Timeout => {
                // No quarantine: a timeout depends on what else ran. The next run starts heavy.
                let key = Key::of_contents(&fl.req.contents);
                if !self.timed_out.contains(&key) {
                    if self.timed_out.len() >= TIMED_OUT_KEPT {
                        self.timed_out.pop_front();
                    }
                    self.timed_out.push_back(key);
                }
                false
            }
            Why::Memory(MemKill::Culprit) => self.quarantine(id, &fl.req, Kind::Memory, culprit_detail(held_thread)),
            Why::Memory(_) => self.quarantine(id, &fl.req, Kind::Memory, figures.clone()),
            _ => false,
        };
        let mut events = fl.events | if quarantined { QUARANTINED } else { 0 };
        let c = &self.shared.counters;
        if matches!(why, Why::Timeout | Why::Memory(_) | Why::Capacity) {
            events |= SERVER_KILLED;
            c.killed.fetch_add(1, Relaxed);
        }
        match why {
            Why::Memory(_) => {
                events |= MEMORY_KILLED;
                c.memory_killed.fetch_add(1, Relaxed);
            }
            Why::MemoryRetry => {
                events |= MEMORY_RETRY;
                c.memory_retries.fetch_add(1, Relaxed);
            }
            _ => {}
        }
        let cfg = &self.shared.cfg;
        let killed = |code: i32, path: AnswerPath, reason: String| Outcome {
            kind: OutcomeKind::Killed,
            exit_code: code,
            stdout: Arc::default(),
            stats_json: String::new(),
            path,
            reason,
            check_id: id,
            queue_ms,
            run_ms,
            hold: fl.hold,
            mem: fl.mem,
            mem_thread: fl.thread,
            mem_peak_limit: peak_limit(&fl),
            events,
            attach: None,
        };
        let outcome = match why {
            Why::Timeout => {
                c.timeouts.fetch_add(1, Relaxed);
                killed(cfg.timeout_exit_code, AnswerPath::Timeout, format!("killed: timeout after {} s", cfg.timeout_s))
            }
            Why::Api => {
                c.cancelled.fetch_add(1, Relaxed);
                killed(cfg.cancel_exit_code, AnswerPath::Cancelled, "killed: cancelled".into())
            }
            Why::Unwanted => {
                c.cancelled.fetch_add(1, Relaxed);
                killed(cfg.cancel_exit_code, AnswerPath::Cancelled, "killed: no client left".into())
            }
            Why::Shed => killed(cfg.memory_exit_code, AnswerPath::Memory, "killed: shed".into()),
            Why::Memory(MemKill::Configured) => killed(cfg.memory_exit_code, AnswerPath::Memory, "killed: memory limit".into()),
            Why::Memory(MemKill::Evidence) => {
                killed(cfg.memory_exit_code, AnswerPath::Memory, format!("killed: over the memory limit ({figures})"))
            }
            Why::Memory(MemKill::Culprit) => {
                let mut o = killed(cfg.memory_exit_code, AnswerPath::Memory, culprit_reason(held_thread));
                o.events |= MEMORY_CULPRIT;
                o
            }
            // Nobody waits for a header of the warm-up.
            Why::MemoryWarm => Outcome {
                kind: OutcomeKind::Error,
                ..killed(0, AnswerPath::Memory, "cancelled for the server's memory limit".into())
            },
            Why::MemoryRetry => {
                let interim = Arc::new(Outcome {
                    kind: OutcomeKind::Retry,
                    ..killed(0, AnswerPath::MemoryRetry, {
                        let next = next_lane(&fl).name();
                        let at = fl.thread.map(|_| format!(" at {} (its own threads)", gb_text(held_thread))).unwrap_or_default();
                        format!("stopped for memory{at}: requeued: {next} lane, runs again in the server ({figures})")
                    })
                });
                self.run_again(id, fl, interim, Again::Memory);
                return true;
            }
            Why::Capacity => {
                c.capacity_kills.fetch_add(1, Relaxed);
                killed(cfg.memory_exit_code, AnswerPath::Capacity, "killed: machine capacity critical".into())
            }
            Why::Restart => Outcome { kind: OutcomeKind::Retry, ..killed(0, AnswerPath::Retry, RESTARTING.into()) },
            Why::Shutdown => Outcome { kind: OutcomeKind::Retry, ..killed(0, AnswerPath::Retry, SHUTTING_DOWN.into()) },
        };
        if let Some(b) = fl.running.and_then(|(wid, _)| self.workers.get_mut(&wid)).and_then(|w| w.busy.as_mut()) {
            b.answered = Some((outcome.exit_code, why.answered_as()));
        }
        // for a "retry": the next server's deadline counts what ran here and before
        let ran = fl.ran_before + Duration::from_secs_f64(run_ms / 1000.0);
        for w in &fl.waiters {
            w.ran_total_ms.store(ran.as_millis() as u64, SeqCst);
        }
        self.answer(fl.waiters, Arc::new(outcome));
        true
    }

    /// A check runs again under a new id, with the same waiters; each waiter's request thread writes
    /// the line of the attempt that ended (`interim`) and waits on. `Again::Memory`: stopped for memory,
    /// it is held until its stopped attempt has ended and the footprint is back under the limit
    /// (`release_retries`). `Again::Isolated`: the engine declined or panicked; the isolated rerun is
    /// queued first at once.
    fn run_again(&mut self, id: u64, fl: Flight, interim: Arc<Outcome>, again: Again) {
        let new_id = self.next_id;
        self.next_id += 1;
        let mut req = (*fl.req).clone();
        req.id = new_id;
        for slot in &fl.waiters {
            slot.flight.store(new_id, SeqCst);
            slot.running.store(false, SeqCst);
            slot.interim.push(interim.clone());
        }
        let (now, key) = (Instant::now(), fl.key);
        let file = fl.req.file_name.clone();
        let memory = again == Again::Memory;
        let (attempt, isolated, events, held_for) = if memory {
            (fl.attempt.saturating_add(1), fl.isolated, RETRIED | (fl.events & ISOLATED), Some(id))
        } else {
            (fl.attempt, true, ISOLATED | (fl.events & RETRIED), None)
        };
        // stopped for memory: `next_lane`
        let peak = fl.peak.max(fl.thread.unwrap_or(0));
        let growing = fl.thread_rate.bytes_s() * self.rate_scale() > GROWING_BYTES_S;
        let need = fl.need.max(if memory && growing { peak.saturating_mul(2) } else { peak });
        // A need over every limit was never admitted (rc9l, lf-bench-9: 5b35e29bc012, cut at 24 GB as
        // the newest over its grant, needed 2 x 26 GB = 52 GB > hard 47.2 GB and waited 1,609 s to its
        // deadline; stock answers it in 857 s): at most the solo limit, and in the solo lane when it
        // cannot fit the heavy lane beside anything.
        let solo_cap = self.solo_limit_now();
        let need = if solo_cap > 0 { need.min(solo_cap.max(peak)) } else { need };
        let mut lane = if memory { next_lane(&fl) } else { fl.lane };
        let top = self.admission_top();
        if lane == Lane::Heavy && top > 0 && need > top.saturating_sub(self.idle_base) {
            lane = Lane::Solo;
        }
        let mem_stops = fl.mem_stops.saturating_add(memory as u8);
        self.flights.insert(
            new_id,
            Flight {
                req: Arc::new(req),
                cancel: CancelToken::new(),
                running: None,
                hold: Holds::default(),
                held_by: self.held_by,
                held_since: now,
                mem: None,
                mem_poll: None,
                mem_raw: None,
                thread: None,
                touched: None,
                floor: None,
                events,
                attempt,
                isolated,
                held_for,
                submitted: now,
                still_since: None,
                thread_rate: Rate::default(),
                lane,
                peak,
                need,
                to_solo: false,
                queued_at: None,
                thread_peak: 0,
                stop_at: 0,
                mem_stops,
                ran_before: fl.ran_before + fl.running.map_or(Duration::ZERO, |(_, started)| now.saturating_duration_since(started)),
                ..fl
            },
        );
        self.by_key.insert(key, new_id);
        if memory {
            self.shared.log(format!(
                "check {id} ({file}) was stopped for memory at {} (its own threads): requeued: {} lane, as check {new_id}, once it has ended and the footprint is back under the limit; its client waits on",
                gb_text(peak),
                lane.name()
            ));
        } else {
            self.shared.counters.isolated_reruns.fetch_add(1, Relaxed);
            self.shared.log(format!("check {id} ({file}): {}; it runs once more, isolated, as check {new_id}", interim.reason));
            self.queue.push_front(new_id);
            self.dispatch();
        }
    }

    /// Queues, ahead of everything else, the checks held for another run whose stopped attempt has
    /// ended, once the footprint (as just sampled) is under the soft limit (the hard one when there is
    /// no soft one).
    fn release_retries(&mut self, footprint: u64) {
        let cfg = &self.shared.cfg;
        let limit = if cfg.memory_soft_bytes > 0 { cfg.memory_soft_bytes } else { cfg.memory_hard_bytes };
        if limit > 0 && footprint > limit {
            return;
        }
        self.release_retries_now();
    }

    /// `release_retries` with no check running, over the soft limit but under the hard one: the server
    /// does not leave while requests wait (`escalate`), so a held run is queued now, to run alone.
    fn release_retries_idle(&mut self, footprint: u64) {
        let cfg = &self.shared.cfg;
        if self.busy() || (cfg.memory_hard_bytes > 0 && footprint > cfg.memory_hard_bytes) {
            return;
        }
        self.release_retries_now();
    }

    fn release_retries_now(&mut self) {
        let running: Vec<u64> = self.workers.values().filter_map(|w| w.busy.as_ref().map(|b| b.id)).collect();
        let mut ready: Vec<u64> = self
            .flights
            .iter()
            .filter(|(_, fl)| fl.held_for.is_some_and(|v| !running.contains(&v)))
            .map(|(id, _)| *id)
            .collect();
        ready.sort_unstable();
        for id in ready.into_iter().rev() {
            if let Some(fl) = self.flights.get_mut(&id) {
                let was = fl.held_for.take().unwrap_or(0);
                self.shared.log(format!("check {id} ({}), the new run of check {was}, is queued ahead of new work", fl.req.file_name));
                self.enqueue(id);
                self.progress(id, "admitted");
            }
        }
        self.dispatch();
    }

    fn answer(&self, waiters: Vec<Arc<Slot>>, outcome: Arc<Outcome>) {
        for (i, slot) in waiters.into_iter().enumerate() {
            slot.reply.fill(Answer { outcome: outcome.clone(), joined: i > 0 });
        }
    }

    fn done(&mut self, wid: u64, id: u64, result: WorkResult, run_ms: f64, kept_out: KeptOut) {
        // the stop path's latency, for the early stop (`stop_latency`): cancel for memory to the end
        if let Some(t) = self
            .workers
            .get(&wid)
            .and_then(|w| w.busy.as_ref())
            .filter(|b| b.id == id && matches!(b.why, Some(Why::Memory(_) | Why::MemoryRetry)))
            .and_then(|b| b.cancelled_at)
        {
            let took = t.elapsed().as_secs_f64().min(60.0);
            if self.stop_latencies.len() >= 16 {
                self.stop_latencies.pop_front();
            }
            self.stop_latencies.push_back(took);
            let mut v: Vec<f64> = self.stop_latencies.iter().copied().collect();
            v.sort_by(f64::total_cmp);
            self.stop_latency_s = v[v.len() / 2];
        }
        self.end_overshoot(id);
        let live = matches!(self.flights.get(&id), Some(fl) if matches!(fl.running, Some((w, _)) if w == wid));
        self.crash.end(id, live);
        if self.solo_running == Some(id) {
            self.solo_running = None;
        }
        if live && self.flights.get(&id).is_some_and(|fl| fl.staged) {
            self.stage_passed();
        }
        let file = self.workers.get(&wid).and_then(|w| w.busy.as_ref()).filter(|b| b.id == id).map(|b| b.file.clone());
        if let Some(w) = self.workers.get_mut(&wid) {
            if w.busy.as_ref().map(|b| b.id) == Some(id) {
                w.busy = None;
                if self.stop_started.is_some() || w.warm {
                    w.inbox.push(Job::Exit);
                } else {
                    self.idle.push(wid);
                }
            }
        }
        // A given-up check's engine call has returned: whether the forced stop took.
        if let (Some(l), WorkResult::Response(r)) = (self.lost.get(&wid).filter(|l| l.id == id), &result) {
            let declined = Json::parse(&r.stats_json).ok().and_then(|j| j.get("declined").and_then(Json::as_str).map(str::to_string));
            let how = match declined.as_deref() {
                Some(d) if d.contains("stopped by force") => "stopped by force: its thread stays parked and keeps what it holds until a restart",
                Some(d) if d.contains("abandoned") => "could not be stopped safely: its thread runs on, the engine tries again later",
                _ => "returned by itself",
            };
            self.shared.log(format!("check {id} ({}), given up: {how}", l.file));
        }
        // A cancelled check is no longer in the table and whatever its engine call returned is dropped.
        if live {
            let fl = self.flights.remove(&id).unwrap();
            self.by_key.remove(&fl.key);
            self.complete(id, fl, result, run_ms, kept_out);
        } else {
            self.orphans_of(id, file.unwrap_or_default());
        }
        self.dispatch();
    }

    /// A cancelled check's engine call has returned, but threads of Lean's pool may still run tasks
    /// it started (a tactic block that never looks at the cancel: the frontend stops waiting for it,
    /// the task computes on). Nobody will use what they compute: they are marked like a given-up
    /// check's and park at their next slow allocation.
    /// For status: each check marked for parking that still has threads: its threads, and what they
    /// have touched (still part of the footprint: a parked thread keeps what it holds).
    fn marked_json(&self) -> Json {
        let figures = catch_unwind(AssertUnwindSafe(|| (self.shared.thread_memory)())).unwrap_or(None);
        let mut rows = Vec::new();
        for (id, file) in &self.marked {
            let mut threads = 0u64;
            threadmem::each_thread(|_, _, check| threads += u64::from(check == *id));
            if threads == 0 {
                continue;
            }
            // what its threads touched (pages faulted in, counted again after each give-back), and
            // the allocator's live count of it (falls with its reclaim; 0 once its tag is released)
            let bytes = figures.as_ref().and_then(|f| f.iter().find(|(c, _)| c == id).map(|(_, b)| *b));
            let live = self.shared.live_bytes.as_ref().map(|live| read_live(live, *id));
            let held = self.given_up_held.get(id).map(|g| g.bytes);
            rows.push(
                Json::obj()
                    .with("id", *id)
                    .with("file", file.as_str())
                    .with("threads", threads)
                    .with("bytes", live.or(bytes))
                    .with("touched_bytes", bytes)
                    .with("live_bytes", live)
                    .with("held_bytes", held),
            );
        }
        Json::from(rows)
    }

    /// Forgets the marked checks that have no thread left (`tick`).
    fn prune_marked(&mut self) {
        if self.marked.is_empty() {
            return;
        }
        let mut live = std::collections::HashSet::new();
        threadmem::each_thread(|_, _, check| {
            live.insert(check);
        });
        self.marked.retain(|(id, _)| live.contains(id));
    }

    fn orphans_of(&mut self, id: u64, file: String) {
        let mut n = 0;
        threadmem::each_thread(|_, _, check| n += usize::from(check == id));
        if n == 0 || threadmem::is_given_up(id) {
            return;
        }
        threadmem::give_up(id);
        self.shared.counters.orphan_marks.fetch_add(1, Relaxed);
        self.marked.push((id, file.clone()));
        self.shared.log(format!(
            "check {id} returned after its cancel, but {n} thread(s) still work for it: they park at their next allocation"
        ));
        // stopping until they end or park (`police_stopping`); no worker of its own
        let now = Instant::now();
        self.lost.insert(ORPHAN_KEY | id, Lost { id, file, since: now, thread: None, returned: Some(now), window: None, waiting: None });
    }

    /// Given-up threads of the server's own workers (`lost` less the orphaned checks).
    fn lost_workers(&self) -> usize {
        self.lost.keys().filter(|k| *k & ORPHAN_KEY == 0).count()
    }

    /// Lost workers that take a slot: not those of checks tearing down (`tearing_down`), whose threads
    /// only free what the check built.
    fn occupying_lost_workers(&self) -> usize {
        self.lost.iter().filter(|(k, l)| *k & ORPHAN_KEY == 0 && !self.tearing_ids.contains(&l.id) && l.waiting.is_none()).count()
    }

    /// A check of a memory exit before has ended in this server: after `stage` of them, twice as many
    /// may run at once; after 4, no stage limit.
    fn stage_passed(&mut self) {
        if self.stage == 0 {
            return;
        }
        self.stage_done += 1;
        if self.stage_done >= self.stage {
            self.stage_done = 0;
            self.stage = if self.stage >= 4 { 0 } else { self.stage * 2 };
            let now = if self.stage == 0 { "without a stage limit".to_string() } else { format!("{} at a time", self.stage) };
            self.shared.log(format!("requests in flight at a memory exit before now run {now}"));
        }
    }

    fn complete(&mut self, id: u64, mut fl: Flight, result: WorkResult, run_ms: f64, kept_out: KeptOut) {
        if let WorkResult::Response(r) = &result {
            let live_end = self.shared.live_bytes.as_ref().map(|l| read_live(l, id));
            end_figures(&mut fl, &r.stats_json, live_end);
            if let Some(what) = Json::parse(&r.stats_json).ok().and_then(|j| j.get("aborted").and_then(Json::as_str).map(str::to_string)) {
                let at = Json::parse(&r.stats_json).ok().and_then(|j| j.get("abortedAt").and_then(Json::as_str).map(str::to_string));
                self.shared.log(format!(
                    "check {id} ({}) ended by {what} on its thread{}: answered exit {} as stock; the server goes on",
                    fl.req.file_name,
                    at.map(|a| format!(" (at {a})")).unwrap_or_default(),
                    r.exit_code
                ));
            }
        }
        let queue_ms = fl.running.map_or(0.0, |(_, started)| ms(started.duration_since(fl.submitted)));
        let base = |kind, path, reason: String| Outcome {
            kind,
            exit_code: 0,
            stdout: Arc::default(),
            stats_json: String::new(),
            path,
            reason,
            check_id: id,
            queue_ms,
            run_ms,
            hold: fl.hold,
            mem: fl.mem,
            mem_thread: fl.thread,
            mem_peak_limit: peak_limit(&fl),
            events: fl.events,
            attach: None,
        };
        let c = &self.shared.counters;
        let outcome = match result {
            WorkResult::Cached(e) => {
                self.shared.store_stats.hits.fetch_add(1, Relaxed);
                self.shared.writer.push(WriteOp::Touch(fl.key));
                Outcome { exit_code: e.exit_code, stdout: e.stdout, ..base(OutcomeKind::Verdict, AnswerPath::Cache, String::new()) }
            }
            WorkResult::Panic(msg) => {
                c.panics.fetch_add(1, Relaxed);
                self.shared.log(format!("engine panicked on check {id} ({}): {msg}", fl.req.file_name));
                let why = format!("the engine panicked: {msg}");
                let attempt = base(OutcomeKind::Error, AnswerPath::Error, why.clone());
                return self.no_engine_answer(id, fl, attempt, &why);
            }
            WorkResult::Response(r) if r.fallback => {
                let why = Json::parse(&r.stats_json).ok().and_then(|j| j.get("declined").and_then(Json::as_str).map(str::to_string));
                let reason = match &why {
                    Some(why) => format!("the engine declined: {why}"),
                    None => "the engine declined".to_string(),
                };
                // The warm-up reports on its headers itself; the counters are about clients' checks.
                if !fl.warm {
                    c.engine_runs.fetch_add(1, Relaxed);
                    self.count_decline(id, &fl.req.file_name, why.as_deref().unwrap_or("(no reason given)"));
                }
                let attempt = Outcome { stats_json: r.stats_json, ..base(OutcomeKind::Error, AnswerPath::Error, reason.clone()) };
                return self.no_engine_answer(id, fl, attempt, &reason);
            }
            WorkResult::Response(r) => {
                if !fl.warm {
                    c.engine_runs.fetch_add(1, Relaxed);
                    if let Some(used) = warm::entry_of(&fl.req).filter(|_| self.shared.cfg.warm_headers > 0) {
                        self.shared.writer.push(WriteOp::WarmUse(Box::new(used)));
                    }
                }
                Outcome {
                    exit_code: r.exit_code,
                    stdout: Arc::new(r.stdout),
                    stats_json: r.stats_json,
                    ..base(OutcomeKind::Verdict, AnswerPath::Engine, String::new())
                }
            }
        };
        let verdict = outcome.kind == OutcomeKind::Verdict && outcome.path == AnswerPath::Engine;
        let c = &self.shared.counters;
        if verdict && kept_out.deps_changed {
            c.deps_changed.fetch_add(1, Relaxed);
        }
        if verdict && kept_out.names_path {
            c.path_in_output.fetch_add(1, Relaxed);
            if fl.joined {
                // The requests that shared this check may name the search path differently: those that
                // name it as this check did get its answer, the others send theirs again and get a
                // check of their own.
                let own = fl.req.env_var("LEAN_PATH").unwrap_or("").to_string();
                let (same, other): (Vec<_>, Vec<_>) = fl.waiters.into_iter().partition(|s| s.lean_path == own);
                self.answer(other, self.retry(id, "the output names the search path, which this request spells differently"));
                self.answer(same, Arc::new(outcome));
                return;
            }
        }
        let storable = !kept_out.deps_changed && !kept_out.names_path && !kept_out.process_state;
        if fl.cacheable && storable && verdict && cacheable(outcome.exit_code) {
            // Until the writer confirms the entry, identical requests are answered from memory.
            let replay = Outcome {
                kind: OutcomeKind::Verdict,
                exit_code: outcome.exit_code,
                stdout: outcome.stdout.clone(),
                stats_json: String::new(),
                path: AnswerPath::Cache,
                reason: String::new(),
                check_id: id,
                queue_ms: 0.0,
                run_ms: 0.0,
                hold: Holds::default(),
                mem: None,
                mem_thread: None,
                mem_peak_limit: None,
                events: 0,
                attach: None,
            };
            self.recent.insert(fl.key, Arc::new(replay));
            self.shared.writer.push(WriteOp::Put {
                key: fl.key,
                entry: CacheEntry {
                    exit_code: outcome.exit_code,
                    stdout: outcome.stdout.clone(),
                    stats_json: outcome.stats_json.clone(),
                    created_ms: platform::now_ms(),
                },
            });
        }
        self.answer(fl.waiters, Arc::new(outcome));
    }

    /// The engine gave no answer for this attempt (it declined or panicked, or its thread died): the
    /// first time, the check runs once more, isolated; after that, or for a header of the warm-up, the
    /// waiters are answered with an internal error. `attempt` is the attempt's own line.
    fn no_engine_answer(&mut self, id: u64, fl: Flight, attempt: Outcome, why: &str) {
        if self.leaving || self.stop_started.is_some() {
            let o = self.retry(id, if self.leaving { RESTARTING } else { SHUTTING_DOWN });
            self.answer(fl.waiters, o);
            return;
        }
        if !fl.isolated && !fl.warm {
            let interim = Outcome { kind: OutcomeKind::Retry, path: AnswerPath::Rerun, ..attempt };
            self.run_again(id, fl, Arc::new(interim), Again::Isolated);
            return;
        }
        // The warm-up reports on its headers itself.
        if fl.warm {
            self.answer(fl.waiters, Arc::new(attempt));
            return;
        }
        self.shared.counters.errors.fetch_add(1, Relaxed);
        let reason = format!("internal error: {why} (check {id}); this file could not be checked");
        self.shared.log(format!("check {id} ({}): {reason}", fl.req.file_name));
        let o = Outcome { exit_code: INTERNAL_ERROR, reason, ..attempt };
        self.answer(fl.waiters, Arc::new(o));
    }

    fn count_decline(&mut self, id: u64, file: &str, why: &str) {
        let class = reason_class(why);
        let known = self.declines.len() < DECLINE_CLASSES || self.declines.contains_key(&class);
        *self.declines.entry(if known { class } else { OTHER_DECLINES.to_string() }).or_insert(0) += 1;
        let now = Instant::now();
        let (since, shown, hidden) = &mut self.decline_lines;
        if now.duration_since(*since) >= Duration::from_secs(60) {
            (*since, *shown) = (now, 0);
        }
        if *shown >= DECLINE_LINES_PER_MINUTE {
            *hidden += 1;
            return;
        }
        *shown += 1;
        let more = match std::mem::take(hidden) {
            0 => String::new(),
            n => format!(" ({n} declines before it were not logged)"),
        };
        self.shared.log(format!("check {id} ({file}): the engine declined: {why}{more}"));
    }

    fn worker_gone(&mut self, wid: u64) {
        if let Some(l) = self.lost.get_mut(&wid) {
            // The engine's call came back: it ended the check's thread, or gave it up. While threads
            // still work for the check it is stopping, not gone: it keeps its place, its memory and
            // its tag until they end or go inert (`police_stopping`).
            let threads = check_threads(l.id).len();
            if threads > 0 && l.returned.is_none() {
                l.returned = Some(Instant::now());
                self.shared.log(format!(
                    "check {} ({}): the engine has let go of it, but {threads} thread(s) still work for it: counted as \
                     stopping until they end",
                    l.id, l.file
                ));
                return;
            }
            self.lost.remove(&wid);
            // A given-up thread came back after all and ended itself.
            self.ensure_workers();
            self.dispatch();
            return;
        }
        let Some(w) = self.workers.remove(&wid) else { return };
        self.idle.retain(|x| *x != wid);
        if let Some(b) = w.busy {
            self.shared.counters.thread_deaths.fetch_add(1, Relaxed);
            self.shared.log(format!("check thread {wid} died while running check {} ({})", b.id, b.file));
            let live = matches!(self.flights.get(&b.id), Some(fl) if matches!(fl.running, Some((x, _)) if x == wid));
            if live {
                let fl = self.flights.remove(&b.id).unwrap();
                self.by_key.remove(&fl.key);
                let why = "the check's thread died";
                let attempt = Outcome {
                    kind: OutcomeKind::Error,
                    exit_code: 0,
                    stdout: Arc::default(),
                    stats_json: String::new(),
                    path: AnswerPath::Error,
                    reason: why.to_string(),
                    check_id: b.id,
                    queue_ms: fl.running.map_or(0.0, |(_, started)| ms(started.duration_since(fl.submitted))),
                    run_ms: ms(b.started.elapsed()),
                    hold: fl.hold,
                    mem: fl.mem,
                    mem_thread: fl.thread,
                    mem_peak_limit: peak_limit(&fl),
                    events: fl.events,
                    attach: None,
                };
                self.no_engine_answer(b.id, fl, attempt, why);
            }
        }
        if self.stop_started.is_none() {
            self.ensure_workers();
            self.dispatch();
        }
    }

    /// Keeps `concurrency` workers. The first `max_lost_workers` given-up threads are replaced; beyond
    /// that each one keeps occupying a slot, so a misbehaving engine cannot multiply threads.
    fn ensure_workers(&mut self) {
        let occupied = self.occupying_lost_workers().saturating_sub(self.shared.cfg.max_lost_workers);
        while self.workers.values().filter(|w| !w.warm).count() + occupied < self.shared.cfg.concurrency {
            match self.spawn_worker(false) {
                Some(wid) => self.idle.push(wid),
                None => break,
            }
        }
    }

    fn spawn_worker(&mut self, warm: bool) -> Option<u64> {
        let wid = self.next_wid;
        self.next_wid += 1;
        let inbox = Arc::new(Inbox::new());
        let retired = Arc::new(AtomicBool::new(false));
        let (s, i, r) = (self.shared.clone(), inbox.clone(), retired.clone());
        let spawned = thread::Builder::new()
            .name(format!("lf-check-{wid}"))
            .stack_size(self.shared.cfg.check_stack_bytes)
            .spawn(move || worker_main(s, wid, i, r));
        match spawned {
            Ok(handle) => {
                self.workers.insert(wid, Worker { inbox, retired, handle, busy: None, warm });
                Some(wid)
            }
            Err(e) => {
                self.shared.log(format!("cannot start a check thread: {e}"));
                None
            }
        }
    }

    /// Cancelled checks whose work goes on (`status` stopping_checks).
    fn stopping_count(&self) -> usize {
        self.workers.values().filter(|w| w.busy.as_ref().is_some_and(|b| b.cancelled_at.is_some())).count() + self.lost.len()
    }

    /// Second rung of the kill ladder: the engine may stop the work; either way this thread no longer
    /// counts and is replaced.
    /// Never a quarantine: that a check could not be stopped is our failing, not its file's; the
    /// next request for the file is checked as usual.
    fn give_up(&mut self, wid: u64, now: Instant, what: &str) {
        self.give_up_as(wid, now, what, None)
    }

    /// `give_up`, quarantining the file as `kind` (if any).
    fn give_up_as(&mut self, wid: u64, now: Instant, what: &str, kind: Option<Kind>) {
        let Some(w) = self.workers.remove(&wid) else { return };
        let Some(b) = w.busy else { return };
        w.retired.store(true, SeqCst);
        if self.solo_running == Some(b.id) {
            self.solo_running = None;
        }
        // Where its threads are, before the stop: a line in the log, and the first few of a
        // server's life as a full dump next to the stall dumps.
        let (at, dump) = self.where_threads_are(b.id);
        if self.refusals.last.is_none() {
            self.refusals.last = self.engine_refusals();
        }
        self.refusals.checks.push(Refused { id: b.id, file: b.file.clone(), since: now, by: [0; 6], shared_with: 0, threads: Vec::new(), releasing: false, logged: None });
        let engine = self.shared.engine.clone();
        let _ = catch_unwind(AssertUnwindSafe(|| engine.kill(b.id)));
        self.shared.counters.lost_threads.fetch_add(1, Relaxed);
        // why it was cancelled and how long ago: "ignored its cancellation" alone reads as a refused stop
        let (exit_code, answered) = b.answered.unwrap_or((0, "not answered"));
        let cancelled = b.cancelled_at.map(|t| format!(" ({answered}, {:.1} s ago)", now.duration_since(t).as_secs_f64())).unwrap_or_default();
        self.shared.log(format!(
            "check {} ({}) {what}{cancelled}; thread {wid} given up: the engine is asked to stop it by force; {at}",
            b.id, b.file
        ));
        if let Some(line) = self.crash.given_up(b.id) {
            self.shared.log(line);
        }
        // Its threads are parked at their next slow allocation (a runtime with the hook); not while
        // its thread is in its header pass, whose import other checks may be waiting for.
        if threadmem::in_header_pass(b.id) {
            self.shared.log(format!("check {} ({}) is in its header pass: its threads are marked for parking when it has left it", b.id, b.file));
            self.park_later.push(b.id);
        } else {
            threadmem::give_up(b.id);
        }
        self.marked.push((b.id, b.file.clone()));
        if let Some(kind) = kind {
            self.quarantine(b.id, &b.req, kind, String::new());
        }
        // Its client has its answer already; the thread that did not stop is a bug of its own, except
        // when nobody waited for it: a client that left is not a defect, only counted.
        if matches!(b.why, Some(Why::Unwanted)) {
            self.shared.counters.client_left_given_up.fetch_add(1, Relaxed);
        } else {
            // the exit code its client got, and the kind of the answer in the reason
            self.shared.bundles.file_later(crate::bundles::Job {
                kind: "given-up",
                file: b.file.clone(),
                contents: Some(b.req.contents.clone()),
                argv: vec![b.req.file_name.clone()],
                cwd: b.req.cwd.clone(),
                lean_path: b.req.env_var("LEAN_PATH").map(str::to_string),
                exit_code,
                reason: format!("check {} ({}) {what}{cancelled}; its thread was given up, a forced stop asked for (answered: {answered})", b.id, b.file),
                check_id: Some(b.id),
                about: vec![format!("check {} ", b.id), format!("(check {})", b.id), format!("{} ({})", b.id, b.file)],
                after_request: Some(Duration::from_secs(2)),
                // the stack dump of its threads at the give-up, as `attached/<dir>`
                attach: dump,
                ..Default::default()
            });
        }
        let touched = self.flights.get(&b.id).and_then(|fl| fl.touched).unwrap_or(0);
        let live = self.shared.live_bytes.as_ref().map(|live| read_live(live, b.id));
        let g = self.given_up_held.entry(b.id).or_default();
        g.bytes = live.unwrap_or(g.bytes.max(touched));
        if touched > 0 {
            g.at_give_up.get_or_insert(touched);
        }
        self.lost.insert(wid, Lost { id: b.id, file: b.file, since: now, thread: None, returned: None, window: None, waiting: None });
        if self.stop_started.is_none() {
            self.ensure_workers();
            self.dispatch();
        }
    }

    /// Where the threads of check `id` are now: for each, its tid, its state (running, or the system
    /// call it waits in) and the function of its pc; plus the directory of a full stack dump, for the
    /// first `GIVEN_UP_DUMPS` given-up checks of this server (returned too, for the check's bundle).
    fn where_threads_are(&mut self, id: u64) -> (String, Option<std::path::PathBuf>) {
        const GIVEN_UP_DUMPS: u32 = 8;
        let shared = self.shared.clone();
        let dump = if self.given_up_dumps < GIVEN_UP_DUMPS {
            self.given_up_dumps += 1;
            let stamp = platform::rfc3339(platform::now_ms()).replace([':', '-'], "");
            let dir = shared.layout.root.join("given-up").join(format!("{}-check{id}", stamp.split('.').next().unwrap_or(&stamp)));
            crate::prof::stacks(&dir, &format!("check {id} given up")).map(|j| (j, Some(dir)))
        } else {
            Err("no dump (enough of them in this server)".to_string())
        };
        // `stacks` returns its summary; the threads are in the file it wrote
        let file = dump.as_ref().ok().and_then(|(_, d)| d.as_ref()).and_then(|d| std::fs::read_to_string(d.join("stacks.json")).ok());
        let parsed = file.and_then(|t| Json::parse(&t).ok());
        let each = threads_of(id, parsed.as_ref());
        let dir = match &dump {
            Ok((_, Some(dir))) => format!("; stacks in {}", dir.display()),
            Ok(_) => String::new(),
            Err(e) => format!("; {e}"),
        };
        let line = format!("its threads: {}{dir}", if each.is_empty() { "none tagged".to_string() } else { each.join(", ") });
        (line, dump.ok().and_then(|(_, d)| d))
    }

    /// The engine's refused stop signals by reason since its start, if it counts them.
    fn engine_refusals(&self) -> Option<[u64; 6]> {
        let text = catch_unwind(AssertUnwindSafe(|| self.shared.engine.status_json())).ok().flatten()?;
        let e = Json::parse(&text).ok()?;
        let by = e.get("own").unwrap_or(&e).get("stop_refusals_by_reason")?.as_arr()?;
        let mut out = [0; 6];
        for (o, n) in out.iter_mut().zip(by) {
            *o = n.as_u64()?;
        }
        Some(out)
    }

    /// Credits what the engine's refusal counts grew by to the given-up checks that still have
    /// threads (`Refusals`), forgets those without, and logs a line for each that has refused
    /// `REFUSED_MIN` signals over `REFUSED_OVER` (again every `REFUSED_LOG_EVERY`), with where its
    /// threads are.
    fn police_refusals(&mut self, now: Instant) {
        if self.refusals.next_poll.is_some_and(|t| now < t) {
            return;
        }
        self.refusals.next_poll = Some(now + REFUSED_POLL);
        let mut live = std::collections::HashSet::new();
        threadmem::each_thread(|_, _, check| {
            live.insert(check);
        });
        self.refusals.checks.retain(|r| live.contains(&r.id));
        if self.refusals.checks.is_empty() {
            self.refusals.last = None;
            return;
        }
        let Some(counts) = self.engine_refusals() else { return };
        let before = self.refusals.last.replace(counts).unwrap_or(counts);
        let others = self.refusals.checks.len() - 1;
        for r in &mut self.refusals.checks {
            for i in 0..6 {
                r.by[i] += counts[i].saturating_sub(before[i]);
            }
            r.shared_with = r.shared_with.max(others);
        }
        let due: Vec<usize> = (0..self.refusals.checks.len())
            .filter(|&i| {
                let r = &self.refusals.checks[i];
                r.by.iter().sum::<u64>() >= REFUSED_MIN
                    && now.duration_since(r.since) >= REFUSED_OVER
                    && r.logged.is_none_or(|t| now.duration_since(t) >= REFUSED_LOG_EVERY)
            })
            .collect();
        if due.is_empty() {
            return;
        }
        let snapshot = crate::prof::threads_now("stop refused").ok();
        for i in due {
            let r = &mut self.refusals.checks[i];
            r.threads = threads_of(r.id, snapshot.as_ref());
            r.releasing = r.threads.iter().any(|t| releasing_memory(t));
            r.logged = Some(now);
            let shared = match r.shared_with {
                0 => String::new(),
                n => format!(" (counted for the whole process: {n} other given-up check(s) had threads meanwhile)"),
            };
            let releasing = if r.releasing { " (a thread is giving memory back in the allocator's free loop: refused there until it is done)" } else { "" };
            self.shared.log(format!(
                "check {} ({}): its stop was refused {} times in {:.0} s since it was given up{shared}: {}{releasing}; its threads: {}",
                r.id,
                r.file,
                r.by.iter().sum::<u64>(),
                now.duration_since(r.since).as_secs_f64(),
                refusal_text(&r.by),
                if r.threads.is_empty() { "none tagged".to_string() } else { r.threads.join(", ") }
            ));
        }
    }

    /// For status: the given-up checks shown as refusing their stop (`police_refusals`).
    fn refusals_json(&self, now: Instant) -> Json {
        let rows: Vec<Json> = self
            .refusals
            .checks
            .iter()
            .filter(|r| r.logged.is_some())
            .map(|r| {
                let mut by = Json::obj();
                for (i, n) in r.by.iter().enumerate().filter(|(_, n)| **n > 0) {
                    by = by.with(REFUSAL_REASONS[i], *n);
                }
                Json::obj()
                    .with("id", r.id)
                    .with("file", r.file.as_str())
                    .with("given_up_s", (now.duration_since(r.since).as_secs_f64() * 10.0).round() / 10.0)
                    .with("refusals", r.by.iter().sum::<u64>())
                    .with("by_reason", by)
                    .with("shared_with", r.shared_with)
                    .with("releasing", r.releasing)
                    .with("threads", Json::from(r.threads.iter().map(|t| Json::from(t.as_str())).collect::<Vec<_>>()))
                    .with("threads_sampled_s_ago", r.logged.map(|t| now.duration_since(t).as_secs()))
            })
            .collect();
        Json::from(rows)
    }

    /// A check cancelled for memory that still grows is not given the grace period: every second of
    /// it is more memory, and what ignores the cancel (the interpreter never looks at it) will ignore
    /// it to the end. Growing means: at a poll `memory_kill_wait_s` or more after the cancel the
    /// engine's figure is above the one at the cancel and above the one of the poll before. A check
    /// that tears down what it built has a falling figure and keeps the grace.
    fn police_cancelled_growth(&mut self, now: Instant) {
        let shared = self.shared.clone();
        let wait = shared.cfg.memory_kill_wait_s;
        if wait <= 0.0 {
            return;
        }
        let mut growing = Vec::new();
        let over_soft = self.pressure.is_some();
        let footprint = shared.footprint_bytes.load(Relaxed);
        // its own threads' figure where the host has it: the engine's grows with every other check
        let threads = catch_unwind(AssertUnwindSafe(|| (shared.thread_memory)())).unwrap_or(None);
        for (wid, w) in self.workers.iter_mut() {
            let Some(b) = w.busy.as_mut() else { continue };
            let (Some(cancelled), Some((at_cancel, last))) = (b.cancelled_at, b.held) else { continue };
            // Early force is for memory: a check cancelled for it, or any cancelled check while the
            // footprint is over the soft limit. Otherwise it keeps the whole `cancel_grace_s` to see
            // its cancel (a deadline cut or a departed client costs no memory worth a lost thread).
            let for_memory = matches!(b.why, Some(Why::Memory(_) | Why::MemoryWarm | Why::MemoryRetry | Why::Capacity));
            if !for_memory && !over_soft {
                continue;
            }
            let own = match &shared.live_bytes {
                Some(live) => Some(read_live(live, b.id)),
                None => threads.as_ref().and_then(|t| t.iter().find(|(c, _)| *c == b.id).map(|(_, v)| *v)),
            };
            let Some(held) = own.or_else(|| catch_unwind(AssertUnwindSafe(|| shared.engine.check_memory(b.id))).unwrap_or(None)) else { continue };
            b.held = Some((at_cancel, held));
            let since = now.duration_since(cancelled);
            // What it can really have added: no more than it touched, nor than the footprint grew.
            // Without the allocator's count `held` is what its threads touched, which also counts
            // every page freed and touched again: a check that churns memory touches more while it
            // holds no more, so the footprint has to have grown too.
            let real = (held - at_cancel.min(held)).min(footprint.saturating_sub(b.footprint_at_cancel));
            let grows = held > last && real >= FORCE_MIN_GROWTH;
            // Soak 3: a memory victim grew 4.6 -> 20.2 GB in the 2.3 s it was given to see its
            // cancel. Over the soft limit, or past EARLY_FORCE_GROWTH of real growth, the first poll
            // that sees it grow gives it up; otherwise after `memory_kill_wait_s`.
            let early = grows && (over_soft || real > EARLY_FORCE_GROWTH);
            if early || (grows && since >= secs(wait)) {
                let why = if over_soft {
                    "the footprint is over the soft limit".to_string()
                } else if real > EARLY_FORCE_GROWTH {
                    format!("{} MB more since its cancel", real >> 20)
                } else {
                    format!("{:.2} s after it", since.as_secs_f64())
                };
                let figures = if shared.live_bytes.is_some() {
                    format!("own threads {} -> {} MB", at_cancel >> 20, held >> 20)
                } else {
                    format!(
                        "{} MB more: its threads touched {} MB more, the footprint grew {} MB",
                        real >> 20,
                        (held - at_cancel.min(held)) >> 20,
                        footprint.saturating_sub(b.footprint_at_cancel) >> 20
                    )
                };
                growing.push((*wid, format!(
                    "still growing {:.1} s after its cancel ({figures}; {why}): stopped by force",
                    since.as_secs_f64()
                )));
            }
        }
        for (wid, what) in growing {
            shared.counters.early_kills.fetch_add(1, Relaxed);
            self.give_up(wid, now, &what);
        }
    }

    /// Given-up checks whose engine call returned while threads still worked for them: an entry ends
    /// when no thread works for the check any more, or when its threads go inert (parked at an
    /// allocation, or waiting for good), with a log line each.
    fn police_stopping(&mut self, now: Instant) {
        let mut over = Vec::new();
        for (wid, l) in self.lost.iter_mut() {
            let Some(returned) = l.returned else { continue };
            let tids = check_threads(l.id);
            if tids.is_empty() {
                over.push((*wid, format!("its last thread ended {:.1} s after the engine let go of it", now.duration_since(returned).as_secs_f64())));
                continue;
            }
            let cpu: u64 = tids.iter().filter_map(|&tid| threadmem::thread_cpu_ns(tid)).sum();
            match l.window {
                Some((from, cpu0)) if now.duration_since(from) >= STOPPING_WINDOW => {
                    let used = Duration::from_nanos(cpu.saturating_sub(cpu0));
                    if used < STOPPING_CPU && lf_core::allocstat::release_held(l.id) {
                        // Asleep or waiting outside an allocation, not parked at one: its reclaim answers
                        // RUNNING until its threads park or end (rc9e test_teardown: given up during an
                        // `IO.sleep`, dropped as inert, its 353 MB were then nobody's and the server left
                        // with its requeued request waiting). Kept, its memory counted, while the reclaim
                        // is pending; no slot meanwhile.
                        if l.waiting.is_none() {
                            l.waiting = Some(now);
                            self.shared.log(format!(
                                "check {} ({}): its {} thread(s) used {} ms of processor in {} ms but are not parked at an allocation (its reclaim is pending): asleep or waiting; still given up, its memory counted, no slot, until the reclaim answers or they end",
                                l.id,
                                l.file,
                                tids.len(),
                                used.as_millis(),
                                now.duration_since(from).as_millis()
                            ));
                        }
                        l.window = Some((now, cpu));
                    } else if used < STOPPING_CPU {
                        over.push((
                            *wid,
                            format!(
                                "its {} thread(s) used {} ms of processor in {} ms (parked or waiting): inert, no longer \
                                 counted as stopping",
                                tids.len(),
                                used.as_millis(),
                                now.duration_since(from).as_millis()
                            ),
                        ));
                    } else {
                        l.waiting = None;
                        l.window = Some((now, cpu));
                    }
                }
                Some(_) => {}
                None => l.window = Some((now, cpu)),
            }
        }
        if over.is_empty() {
            return;
        }
        for (wid, why) in over {
            let Some(l) = self.lost.remove(&wid) else { continue };
            if why.starts_with("its last thread ended") {
                self.stopping_ended += 1;
            } else {
                self.stopping_inert += 1;
            }
            self.shared.log(format!(
                "check {} ({}): {why}; given up {:.1} s before",
                l.id,
                l.file,
                now.duration_since(l.since).as_secs_f64()
            ));
        }
        if self.stop_started.is_none() {
            self.ensure_workers();
            self.dispatch();
        }
    }

    fn tick(&mut self, now: Instant) {
        self.prune_marked();
        self.police_stopping(now);
        let parked = threadmem::parked_threads();
        if parked != self.parked_seen {
            let ids: Vec<String> = self.lost.values().map(|l| format!("{} ({})", l.id, l.file)).collect();
            self.shared.log(format!(
                "{} thread(s) of given-up checks parked at an allocation ({} since the start); given-up checks: {}",
                parked - self.parked_seen,
                parked,
                if ids.is_empty() { "none".to_string() } else { ids.join(", ") }
            ));
            self.parked_seen = parked;
        }
        if !self.park_later.is_empty() {
            let lost: Vec<u64> = self.lost.values().map(|l| l.id).collect();
            self.park_later.retain(|&id| {
                if !lost.contains(&id) {
                    return false;
                }
                if threadmem::in_header_pass(id) {
                    return true;
                }
                threadmem::give_up(id);
                false
            });
        }
        if let Some(line) = self.crash.tick(now) {
            self.shared.log(line);
            self.dispatch();
        }
        self.police_refusals(now);
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let timeout = secs(cfg.timeout_s);
        let over_soft = self.pressure.is_some();
        // A check that sees its cancel frees its memory; one stopped by force keeps it until a
        // restart: without memory urgency it is given longer.
        let grace = |why: Option<Why>| {
            let unhurried = matches!(why, Some(Why::Timeout | Why::Unwanted | Why::Api)) && !over_soft;
            secs(if unhurried { cfg.cancel_grace_no_memory_s.max(cfg.cancel_grace_s) } else { cfg.cancel_grace_s })
        };
        let mut timed_out = Vec::new();
        let mut give_up = Vec::new();
        let mut dead = Vec::new();
        for (wid, w) in &self.workers {
            if w.handle.is_finished() {
                dead.push(*wid);
            } else if let Some(b) = &w.busy {
                match b.cancelled_at {
                    // one deadline per request: the run time of its earlier attempts counts, the
                    // time it waited in the queue or a lane does not
                    None if now.duration_since(b.started) + b.ran_before >= timeout => timed_out.push(b.id),
                    Some(t) if now.duration_since(t) >= grace(b.why) => give_up.push(*wid),
                    _ => {}
                }
            }
        }
        for id in timed_out {
            self.cancel_flight(id, Why::Timeout);
        }
        for wid in give_up {
            // A check in its header pass does the import other checks of the header wait for and
            // that warms the server; it cannot be stopped there, and given up it would count toward
            // the watchdog's limit. Unless memory is short, it is left to finish the pass: the body
            // then starts with its cancel already set and ends at once.
            let Some(b) = self.workers.get_mut(&wid).and_then(|w| w.busy.as_mut()) else { continue };
            let for_memory = matches!(b.why, Some(Why::Memory(_) | Why::MemoryWarm | Why::MemoryRetry | Why::Capacity));
            if threadmem::in_header_pass(b.id) && !for_memory && !over_soft {
                if !b.spared {
                    b.spared = true;
                    shared.counters.header_spared.fetch_add(1, Relaxed);
                    shared.log(format!(
                        "check {} ({}) ignored its cancellation in its header pass: left to finish the import, not given up",
                        b.id, b.file
                    ));
                }
                continue;
            }
            self.give_up(wid, now, "ignored its cancellation");
        }
        for wid in dead {
            self.worker_gone(wid);
        }

        if now >= self.next_capacity_poll {
            self.next_capacity_poll = now + Duration::from_millis(cfg.capacity_poll_ms);
            self.read_capacity(cfg);
            if self.capacity == Level::Critical {
                let ids: Vec<u64> = self.flights.keys().copied().collect();
                for id in ids {
                    self.cancel_flight(id, Why::Capacity);
                }
            }
        }

        if now >= self.stall.next_poll {
            self.stall.next_poll = now + STALL_POLL;
            self.police_stalls(now);
        }
        if now >= self.next_mem_poll {
            let poll = Duration::from_millis(cfg.memory_poll_ms);
            self.next_mem_poll = now + if self.near_limit() { poll.min(NEAR_LIMIT_POLL) } else { poll };
            // What threads touched, then the footprint, then the figures: each check's figure is
            // scaled by the real growth read now, not one poll old (a check that just grew would be
            // scaled down by growth not yet counted); growth between the two reads only raises the
            // scale, which is at most 1.
            let threads = catch_unwind(AssertUnwindSafe(|| (shared.thread_memory)())).unwrap_or(None);
            let fp = (shared.footprint)().map(|own| {
                let external = catch_unwind(AssertUnwindSafe(|| shared.engine.external_memory())).unwrap_or(0);
                let fp = own.saturating_add(external);
                shared.external_bytes.store(external, Relaxed);
                shared.footprint_bytes.store(fp, Relaxed);
                fp
            });
            // The idle base, before the figures are scaled by growth over it: the footprint with
            // nothing running; when checks ran from the first poll on (a busy start, a slow first
            // tick), the footprint less what their threads touched, never the footprint with them in
            // it (that base would scale every check down by its own memory).
            if let Some(fp) = fp {
                if !self.busy() {
                    self.idle_base = fp;
                    self.idle_seen = true;
                    // what given-up checks hold is in the idle base from now on
                    self.given_up_held.retain(|_, g| g.ended_at.is_none());
                    for g in self.given_up_held.values_mut() {
                        g.base = g.bytes;
                    }
                } else if !self.idle_seen {
                    let held: u64 = match &shared.live_bytes {
                        Some(live) => self.flights.iter().filter(|(_, fl)| fl.running.is_some()).map(|(id, _)| read_live(live, *id)).sum(),
                        None => threads.as_ref().map_or(0, |t| t.iter().map(|(_, b)| *b).sum()),
                    };
                    self.idle_base = fp.saturating_sub(held);
                } else if let Some(live) = &shared.live_bytes {
                    // While busy, the base only comes down: to the footprint less what the running
                    // checks hold by the allocator's count. Set at an idle moment while given-up and
                    // ended checks' memory was still being reclaimed, it stuck high under steady load
                    // (rc9m, lf-bench-7: the room and the solo limit fell to 9 GB, solo checks were
                    // cut 12 times, a heavy retry waited 1,610 s to its deadline).
                    let held: u64 = self.flights.iter().filter(|(_, fl)| fl.running.is_some()).map(|(id, _)| read_live(live, *id)).sum();
                    let floor = fp.saturating_sub(held);
                    if floor < self.idle_base {
                        self.idle_base = floor;
                    }
                }
            }
            self.sample_check_memory(threads);
            self.police_check_memory(now);
            self.police_cancelled_growth(now);
            // the server went idle: what the checks freed goes back to the system now
            let busy = self.busy();
            if self.trims.was_busy && !busy {
                self.trims.idle_due = true;
            }
            self.trims.was_busy = busy;
            let fp = match fp {
                Some(fp) if self.trims.idle_due && !busy && self.shared.give_back.is_some() => {
                    let after = self.give_back("no check runs any more");
                    if after.is_some() {
                        self.trims.idle_due = false;
                    }
                    after.or(Some(fp))
                }
                fp => {
                    self.trims.idle_due &= !busy;
                    fp
                }
            };
            if let Some(mut fp) = fp {
                self.note_footprint(now, fp);
                if cfg.memory_abort_bytes > 0 && fp > cfg.memory_abort_bytes {
                    let why = format!("footprint {} MB is over the abort limit of {} MB", fp >> 20, cfg.memory_abort_bytes >> 20);
                    fp = self.give_back(&why).unwrap_or(fp);
                }
                if cfg.memory_abort_bytes > 0 && fp > cfg.memory_abort_bytes {
                    self.police_abort(now, fp);
                } else {
                    self.over_abort_since = None;
                }
                self.police_idle_memory(now, fp);
                self.police_memory(now, fp);
                self.police_held_memory(now, fp);
                self.release_retries(fp);
            }
        }
        self.end_drain(now);
        // Whatever held admission back (memory, capacity) may have cleared.
        if self.stop_started.is_none() {
            self.dispatch();
        }
    }

    /// What a check's `thread_rate` is multiplied by to be a rate of its figure: 1 with the allocator's
    /// live bytes (the rate is of them), else the current `touched_scale` (the rate is of touched pages).
    fn rate_scale(&self) -> f64 {
        if self.shared.live_bytes.is_some() {
            1.0
        } else {
            self.touched_scale
        }
    }

    /// The engine's figure for every running check, once per memory poll.
    /// And what the threads of every check have touched (`ServerOptions::thread_memory`): `None` for
    /// every check when the host does not count it for all threads.
    fn sample_check_memory(&mut self, threads: Option<Vec<(u64, u64)>>) {
        let engine = self.shared.engine.clone();
        // What threads touched counts every page the allocator gave back and faulted in again: a
        // check that churns through arrays touches 0.1 GB/s while it holds 2 GB. The process's real
        // growth over the idle footprint bounds what all checks hold together: each check's figure is
        // its touched bytes scaled down by real growth / everything touched (never up), so that no
        // check is stopped, requeued or sized on touched pages alone.
        // Given-up checks are no running check's: what they hold (`GivenUpHeld`), parked or left
        // behind by a forced stop, is taken out of the real growth, and what their threads touched
        // out of the sum it is divided by. Otherwise memory they leaked would count as the running
        // checks' (a floor as large as all a check touched) and their touched pages would dilute
        // the running checks' shares.
        let footprint = self.shared.footprint_bytes.load(Relaxed);
        let lost_ids: HashSet<u64> = self.lost.values().map(|l| l.id).collect();
        if let Some(t) = &threads {
            for (id, b) in t.iter().filter(|(id, _)| lost_ids.contains(id)) {
                let held = match &self.shared.live_bytes {
                    // what it holds now: falls with its reclaim
                    Some(live) => read_live(live, *id),
                    None => self.given_up_held.get(id).map_or(0, |g| g.bytes).max(*b),
                };
                let g = self.given_up_held.entry(*id).or_default();
                g.bytes = held;
                g.at_give_up.get_or_insert(*b);
                g.ended_at = None;
            }
        }
        if let Some(live) = self.shared.live_bytes.clone() {
            for id in &lost_ids {
                let n = read_live(&live, *id);
                let g = self.given_up_held.entry(*id).or_default();
                g.live = Some((g.live.map_or(n, |(at, _)| at), n));
                g.bytes = n;
            }
        }
        for (id, g) in self.given_up_held.iter_mut() {
            if !lost_ids.contains(id) && g.ended_at.is_none() {
                g.ended_at = Some(footprint);
            }
        }
        // With the allocator's count: the live bytes of the tags of the checks given up now (less what
        // is in the idle base), read from the allocator, and nothing else. A check whose threads have
        // ended is not counted: its tag's leftovers are `ending` (tearing down) or unattributed. rc9j,
        // lf-bench-2: given_up_held_bytes rose 5.1 -> 12.85 GB with no check given up (given_up 0), the
        // ended entries' "held" (bytes at their end less what the footprint fell by since) climbing back
        // with a running check's growth; that drained the server and cut 5 checks. Without the count,
        // as before. Never more than the footprint has grown over the idle base.
        let given_up: u64 = match &self.shared.live_bytes {
            Some(live) => lost_ids.iter().map(|id| read_live(live, *id).saturating_sub(self.given_up_held.get(id).map_or(0, |g| g.base))).sum(),
            None => self.given_up_held.values().map(|g| g.now(footprint)).sum::<u64>(),
        }
        .min(footprint.saturating_sub(self.idle_base));
        self.given_up_bytes = given_up;
        let now = Instant::now();
        let tearing: HashSet<u64> = self.lost.values().filter(|l| self.tearing_down(l, now)).map(|l| l.id).collect();
        // What it holds now, against the raw footprint (as the limits are): the allocator's live count of
        // its tag where there is one (it falls as it frees), else what its threads touched. Not
        // `GivenUpHeld::now`, which an idle poll folds into the idle base.
        self.tearing_bytes = tearing
            .iter()
            .filter_map(|id| self.given_up_held.get(id))
            .map(|g| g.live.map_or(g.bytes, |(_, n)| n))
            .sum::<u64>()
            .min(footprint);
        if tearing != self.tearing_ids {
            for id in tearing.difference(&self.tearing_ids) {
                self.shared.log(format!(
                    "check {id}: given up while tearing down what it built: what it holds ({} MB) is not counted against admission at the soft limit, nor its slot, while its threads work and do not grow (at most {} s)",
                    self.given_up_held.get(id).map_or(0, |g| g.live.map_or(g.bytes, |(_, n)| n)) >> 20,
                    TEARDOWN_WAIT.as_secs()
                ));
            }
            self.tearing_ids = tearing;
        }
        let real = footprint.saturating_sub(self.idle_base).saturating_sub(given_up);
        let touched_all: u64 = threads.as_ref().map_or(0, |t| t.iter().filter(|(id, _)| !lost_ids.contains(id) && !self.given_up_held.contains_key(id)).map(|(_, b)| *b).sum());
        // never 0: the shares keep the order of what the checks touched (the victim of the memory policy)
        let scale = if touched_all == 0 || footprint == 0 { 1.0 } else { (real as f64 / touched_all as f64).clamp(1e-6, 1.0) };
        self.touched_scale = scale;
        // The allocator's exact count, when it has one, is the figure; touched pages scaled are not
        // needed then (still sampled, for status).
        let live = self.shared.live_bytes.clone();
        for (id, fl) in self.flights.iter_mut().filter(|(_, fl)| fl.running.is_some()) {
            fl.mem_raw = catch_unwind(AssertUnwindSafe(|| engine.check_memory(*id))).unwrap_or(None);
            fl.touched = threads.as_ref().map(|t| t.iter().find(|(c, _)| c == id).map_or(0, |(_, b)| *b));
            // the allocator's exact count is both what it holds and the least it holds
            (fl.thread, fl.floor) = match &live {
                Some(live) => {
                    let b = read_live(live, *id);
                    (Some(b), Some(b))
                }
                None => (
                    fl.touched.map(|t| (t as f64 * scale) as u64),
                    fl.touched.map(|t| t.min(real.saturating_sub(touched_all.saturating_sub(t)))),
                ),
            };
            fl.thread_peak = fl.thread_peak.max(fl.thread.unwrap_or(0));
            // what it is charged: the engine's figure no more than its own (`charge`)
            fl.mem_poll = fl.mem_raw.map(|m| charge(live.is_some(), m, fl.thread));
            if let Some(m) = fl.mem_poll {
                let peak = fl.mem.map_or(m as i64, |(_, p)| p.max(m as i64));
                fl.mem = Some((m, peak));
            }
            // The rate is of the exact live figure, or of what its threads touched, unscaled: the scale
            // moves with every other check, and a rate of the scaled figure would set checks that grow
            // alike apart by their size (`rate_scale` scales it where it is used).
            if let Some(t) = if live.is_some() { fl.thread } else { fl.touched } {
                fl.thread_rate.note(Instant::now(), t);
            }
            let (m, peak) = fl.mem.map_or((0, 0), |(m, p)| (m, p.max(0) as u64));
            self.crash.memory(*id, m, peak, fl.thread);
        }
        self.crash.journal.footprint(self.shared.footprint_bytes.load(Relaxed));
        // given-up threads go on working for their checks: their figures show whether they grow
        if let Some(live) = &live {
            for l in self.lost.values_mut() {
                l.thread = Some(read_live(live, l.id));
            }
        } else if let Some(t) = &threads {
            for l in self.lost.values_mut() {
                l.thread = t.iter().find(|(c, _)| *c == l.id).map(|(_, b)| *b).or(l.thread);
            }
        }
        if let Some(live) = &live {
            for (id, o) in self.overshoots.iter_mut() {
                o.most = o.most.max(read_live(live, *id));
            }
        }
        self.release_live_tags();
    }

    /// Drops the allocator's count of every check nothing works for any more: not running, its worker
    /// not busy with it (a cancelled check answered while it is being stopped), and no given-up thread
    /// of it left (`lost`). Once per memory poll, so at most a poll after its end.
    fn release_live_tags(&mut self) {
        let Some(live) = self.shared.live_bytes.clone() else { return };
        let mut alive: HashSet<u64> = self.flights.iter().filter(|(_, fl)| fl.running.is_some()).map(|(id, _)| *id).collect();
        alive.extend(self.workers.values().filter_map(|w| w.busy.as_ref()).map(|b| b.id));
        alive.extend(self.lost.values().map(|l| l.id));
        // a cut check's tag, while what it holds comes back (`ending`)
        let now = Instant::now();
        let mut ending_bytes = 0;
        let ending: Vec<(u64, Instant)> = self.ending.iter().map(|(t, at)| (*t, *at)).collect();
        for (t, at) in ending {
            if alive.contains(&t) {
                continue;
            }
            let n = read_live(&live, t);
            if n >= ENDING_FLOOR && now.duration_since(at) < TEARDOWN_WAIT {
                ending_bytes += n;
                alive.insert(t);
            } else {
                self.ending.remove(&t);
            }
        }
        self.ending_bytes = ending_bytes;
        let over: Vec<u64> = self.live_tags.iter().copied().filter(|t| !alive.contains(t)).collect();
        for t in over {
            let _ = catch_unwind(AssertUnwindSafe(|| (live.release)(t)));
            self.live_tags.remove(&t);
        }
    }

    fn note_footprint(&mut self, now: Instant, fp: u64) {
        self.footprint_rate.note(now, fp);
    }

    /// Whether the footprint grows faster than `GROWING_BYTES_S`.
    fn growing(&self) -> bool {
        self.footprint_rate.bytes_s() > GROWING_BYTES_S
    }

    /// A given-up check's memory is still on its way back: its threads are still there (teardown and
    /// reclaim), for at most `TEARDOWN_WAIT` since the give-up, or for as long as the engine's reclaim
    /// of it has not answered (`allocstat::release_held`: its threads asleep or waiting outside an
    /// allocation make it answer RUNNING until they park, for at most the engine's `RETRY_FOR`).
    fn reclaim_pending(&self, id: u64, now: Instant) -> bool {
        self.lost.values().any(|l| l.id == id && (now.duration_since(l.since) < TEARDOWN_WAIT || lf_core::allocstat::release_held(id)))
            && !check_threads(id).is_empty()
    }

    /// Given-up check `id` still tears down what it built (`tearing_down`): over the hard limit the server
    /// holds admission instead of leaving for a fresh process, which would cost every running check. The
    /// abort limit still applies, and growth of the running checks is met by its horizon (`police_memory`).
    fn teardown_wait(&self, id: u64, now: Instant) -> bool {
        self.lost.values().any(|l| l.id == id && self.tearing_down(l, now))
    }

    /// A given-up check that tears down what it built (rc8 T250: the kernel's caches after its interrupt,
    /// 8-14 GB freed node by node for tens of seconds): given up less than `TEARDOWN_WAIT` ago, threads
    /// that still work for it (an inert one leaves `lost`, `police_stopping`), and that have touched less
    /// than `FORCE_MIN_GROWTH` since the give-up. By its own threads: the footprint's rate still counts
    /// for a while the growth that got it cancelled. What it holds comes back as they run; once they
    /// park (a runtime whose teardown is stoppable: give-up, park, tag reclaim) or end, it is no longer
    /// tearing down and its memory is counted as any given-up check's.
    fn tearing_down(&self, l: &Lost, now: Instant) -> bool {
        let grew = self.given_up_held.get(&l.id).map_or(0, |g| match g.live {
            Some((at, now)) => now.saturating_sub(at),
            None => g.bytes.saturating_sub(g.at_give_up.unwrap_or(g.bytes)),
        });
        grew < FORCE_MIN_GROWTH && now.duration_since(l.since) < TEARDOWN_WAIT && !check_threads(l.id).is_empty()
    }

    /// A memory decision: the figures of every running check, logged with it by the caller and kept for
    /// `status` (`memory.last_decision`).
    fn decision(&mut self, why: &str) -> String {
        let now = Instant::now();
        let mut rows = Vec::new();
        for b in self.workers.values().filter_map(|w| w.busy.as_ref()) {
            let fl = self.flights.get(&b.id);
            rows.push(
                Json::obj()
                    .with("id", b.id)
                    .with("file", b.file.as_str())
                    .with("engine_bytes", fl.and_then(|f| f.mem_poll))
                    .with("thread_bytes", fl.and_then(|f| f.thread))
                    .with("running_s", (now.duration_since(b.started).as_secs_f64() * 10.0).round() / 10.0)
                    .with("thread_rate_bytes_s", fl.map(|f| (f.thread_rate.bytes_s() * self.rate_scale()).round() as i64))
                    .with("attempt", fl.map(|f| f.attempt as u64))
                    .with("lane", fl.map(|f| f.lane.name()))
                    .with("stopping", b.cancelled_at.is_some()),
            );
        }
        let given_up: Vec<Json> = self
            .lost
            .values()
            .map(|l| {
                Json::obj()
                    .with("id", l.id)
                    .with("file", l.file.as_str())
                    .with("thread_bytes", l.thread)
                    .with("given_up_s", (now.duration_since(l.since).as_secs_f64() * 10.0).round() / 10.0)
            })
            .collect();
        let used: Vec<(u64, Option<u64>)> = self.flights.iter().filter(|(_, fl)| fl.running.is_some()).map(|(id, fl)| (*id, fl.mem_poll)).collect();
        let figures = self.memory_figures(&used);
        self.last_decision = Some(
            Json::obj()
                .with("at", platform::rfc3339(platform::now_ms()))
                .with("why", why)
                .with("footprint_bytes", self.shared.footprint_bytes.load(Relaxed))
                .with("rate_bytes_s", self.footprint_rate.bytes_s().round() as i64)
                .with("checks", Json::from(rows))
                .with("given_up", Json::from(given_up))
                .with("allocator", self.alloc_stats()),
        );
        let lost: Vec<String> =
            self.lost.values().map(|l| format!("{} ({}) given up, own threads {}", l.id, l.file, mb_text(l.thread))).collect();
        let figures = if lost.is_empty() { figures } else { format!("{figures}; {}", lost.join(", ")) };
        match self.alloc_stats() {
            Some(s) => format!("{figures}; {}", alloc_text(&s)),
            None => figures,
        }
    }

    /// The allocator's figures (`GiveBack::stats`), if it gives them.
    fn alloc_stats(&self) -> Option<Json> {
        let g = self.shared.give_back.as_ref()?;
        catch_unwind(AssertUnwindSafe(|| (g.stats)())).unwrap_or(None)
    }

    /// A check's own figures for a log line: with the allocator's count, its live bytes; else its share
    /// of the real growth (what victims are ordered by), what its threads touched, and the least it
    /// holds. The engine's figure beside it (`Engine::check_memory`) counts what the process grew by
    /// while the check ran, the other checks' memory included.
    fn own_text(&self, fl: &Flight) -> String {
        match (fl.thread, self.shared.live_bytes.is_some()) {
            (None, _) => String::new(),
            (Some(t), true) => format!(", live {} (the allocator's count)", mb_text(Some(t))),
            (Some(t), false) => format!(
                ", share {} (own threads touched {}, hold at least {})",
                mb_text(Some(t)),
                mb_text(fl.touched),
                mb_text(fl.floor)
            ),
        }
    }

    /// For the log line of a memory victim: every check that holds a check thread with the engine's
    /// figure for it, the one the decision used where there is one (`used`).
    fn memory_figures(&self, used: &[(u64, Option<u64>)]) -> String {
        let now = Instant::now();
        let mut rows: Vec<(u64, String)> = Vec::new();
        for b in self.workers.values().filter_map(|w| w.busy.as_ref()) {
            let mem = match used.iter().find(|(id, _)| *id == b.id) {
                Some((_, m)) => *m,
                None => catch_unwind(AssertUnwindSafe(|| self.shared.engine.check_memory(b.id)))
                    .unwrap_or(None)
                    .map(|m| charge(self.shared.live_bytes.is_some(), m, self.flights.get(&b.id).and_then(|fl| fl.thread))),
            };
            let stopping = if b.cancelled_at.is_some() { ", stopping" } else { "" };
            let secs = now.duration_since(b.started).as_secs_f64();
            let thread = self.flights.get(&b.id).map_or(String::new(), |fl| self.own_text(fl));
            rows.push((b.id, format!("{} ({}) engine estimate {}{thread} after {secs:.1} s{stopping}", b.id, b.file, mb_text(mem))));
        }
        rows.sort();
        let rows: Vec<String> = rows.into_iter().map(|r| r.1).collect();
        format!("checks running: {}", rows.join(", "))
    }

    /// A check is over its limit only when both figures say so: the engine's figure for it and the
    /// fresh memory its own threads have touched are each at least `memory_check_gb`. The evidence is
    /// its own, so it is answered "killed" at once and quarantined, whatever the process holds; the
    /// checks beside it are neither stopped nor charged for it. Where the host does not count memory
    /// by thread for every thread (`thread_memory` gives nothing), this limit does nothing and the
    /// process limits decide.
    fn police_check_memory(&mut self, _now: Instant) {
        let shared = self.shared.clone();
        let (shared_limit, solo_limit) = (self.check_limit(), self.solo_limit_now());
        if shared_limit == 0 && solo_limit == 0 {
            return;
        }
        let running = self.flights.values().filter(|fl| fl.running.is_some());
        if running.clone().any(|fl| fl.thread.is_none()) {
            if !self.no_thread_figures_logged && shared_limit > 0 && running.clone().any(|fl| fl.mem_poll.is_some_and(|m| m >= shared_limit)) {
                self.no_thread_figures_logged = true;
                shared.log(format!(
                    "a check is over the per-check limit of {} MB by the engine's figure, but this host does not count memory by thread: the per-check limit does not act, the process limits do",
                    shared_limit >> 20
                ));
            }
            return;
        }
        // Only what its own threads touched counts: the engine's figure is the growth of the process
        // since its oldest running command began, the same for every check that runs beside it.
        let mut over = Vec::new();
        // By the least it holds (`Flight::floor`), not its proportional share: no check is stopped
        // for memory that the checks beside it may hold.
        // A check that grows is stopped short of its own limit by what it grows over the stop path's
        // latency, so that it ends at the limit, not past it (rc9j, lf-bench-3b: 2e76aedcb693 reached
        // 41.3 GB against its 36 GB stop point, then 46.4 GB, and the kernel killed the server). Its own
        // rate against its own limit, at most an eighth of the limit early: no projection across
        // checks. The latency: a poll, and the measured time such a check goes on growing after its
        // cancel (`growth_stop_s`).
        let latency = self.shared.cfg.memory_poll_ms.min(NEAR_LIMIT_POLL.as_millis() as u64) as f64 / 1000.0 + self.growth_stop_s;
        // A check's limit never drops while it runs, and `stop_at` is the one enforced: the lane's
        // limit now, or the highest it had since the check started (rc9k soaks: stop_at was the limit
        // at the start, lowered by a high idle base or by the shared lane's holdings, while the limit
        // enforced later rose with them: own peaks of 31.8/18.4, 46.3/27.4, 40.9/24.9 GB "over" a
        // stop point that was not the one applied).
        let limits: Vec<(u64, u64)> = self
            .flights
            .iter()
            .filter(|(_, fl)| fl.running.is_some())
            .map(|(id, fl)| (*id, fl.stop_at.max(if fl.lane == Lane::Solo { self.solo_limit_for(fl) } else { shared_limit })))
            .collect();
        for (id, limit) in &limits {
            if let Some(fl) = self.flights.get_mut(id) {
                fl.stop_at = *limit;
            }
        }
        for (id, fl) in self.flights.iter().filter(|(_, fl)| fl.running.is_some()) {
            let Some(thread) = fl.thread else { continue };
            let held = fl.floor.unwrap_or(thread);
            let limit = fl.stop_at;
            let lead = own_lead(self.own_rate(fl), latency, limit);
            if limit > 0 && held.saturating_add(lead) >= limit {
                over.push((held, *id, limit, lead));
            }
        }
        over.sort();
        for (held, id, limit, lead) in over.into_iter().rev() {
            // A solo check at its own limit (the hard limit less the idle footprint, not lowered by what
            // runs beside it) is "killed" only alone: while others run, nothing new starts (its
            // reservation is its own figure) and it runs on; the hard and abort limits apply (rc9k,
            // lf-bench-3b: 92ea48271bf6 and f2316af3b8cf were answered "killed" for 24 h at 30.5 and
            // 25.8 GB, under stock's peaks, because of their neighbours).
            if self.flights.get(&id).is_some_and(|fl| fl.lane == Lane::Solo)
                && shared.cfg.memory_answer == MemoryAnswer::Retry
                && self.workers.values().filter_map(|w| w.busy.as_ref()).any(|b| b.id != id && b.cancelled_at.is_none())
            {
                continue;
            }
            let used: Vec<(u64, Option<u64>)> =
                self.flights.iter().filter(|(_, fl)| fl.running.is_some()).map(|(id, fl)| (*id, fl.mem_poll)).collect();
            let figures = self.memory_figures(&used);
            shared.counters.check_limit_cancels.fetch_add(1, Relaxed);
            let killed_now = shared.cfg.memory_answer == MemoryAnswer::Killed;
            let Some(fl) = self.flights.get_mut(&id) else { continue };
            fl.events |= CHECK_LIMIT;
            let file = fl.req.file_name.clone();
            let thread = fl.thread.unwrap_or(held);
            let touched = fl.touched.unwrap_or(thread);
            let solo = fl.lane == Lane::Solo;
            let (why, what) = if solo {
                (Why::Memory(MemKill::Culprit), format!("alone in the solo lane: the culprit, its client is told \"{}\"", culprit_reason(held)))
            } else if killed_now {
                (Why::Memory(MemKill::Evidence), "stopped, its client is told \"killed\"".to_string())
            } else {
                fl.to_solo = true;
                (Why::MemoryRetry, "stopped: requeued: solo lane".to_string())
            };
            let figure = if shared.live_bytes.is_some() {
                format!("its live bytes {} (the allocator's count; its own threads touched {})", gb_text(held), gb_text(touched))
            } else {
                format!(
                    "it holds at least {} (its share of the process's memory {}, its own threads touched {})",
                    gb_text(held),
                    gb_text(thread),
                    gb_text(touched)
                )
            };
            let early = if held < limit {
                format!(" less what it grows by over the stop path's {latency:.1} s ({})", gb_text(lead))
            } else {
                String::new()
            };
            shared.log(format!(
                "check {id} ({file}): {figure}, over the {} lane's limit of {}{early}: {what}; {figures}",
                if solo { "solo" } else { "shared" },
                gb_text(limit)
            ));
            self.decision(&format!("check {id} ({file}) over its lane's limit"));
            let rate = self.flights.get(&id).map_or(0.0, |fl| self.own_rate(fl));
            self.overshoots.insert(id, Overshoot { file: file.clone(), limit, at_cancel: held, rate, at: Instant::now(), most: held });
            self.cancel_flight(id, why);
        }
    }

    /// How a check cancelled for memory at the hard limit is answered, and the words for the log.
    /// "killed" (and the quarantine) only for a check alone, with nothing else running, over its own
    /// limit; never because of its neighbours. Every other stop is a requeue.
    fn memory_why(&self, id: u64) -> (Why, &'static str) {
        match self.shared.cfg.memory_answer {
            MemoryAnswer::Killed => (Why::Memory(MemKill::Configured), "its client is told \"killed\""),
            MemoryAnswer::Retry if self.alone_over_own_limit(id) => {
                (Why::Memory(MemKill::Culprit), "alone, with nothing else running, over its own limit: it is the culprit, its client is told \"killed\"")
            }
            MemoryAnswer::Retry => (Why::MemoryRetry, "requeued in the server once its attempt has ended (heavy lane; solo lane at a third stop)"),
        }
    }

    /// Whether check `id` runs alone (no other check running and not being stopped) and its own figure
    /// is over its own limit (its lane's).
    fn alone_over_own_limit(&self, id: u64) -> bool {
        let others = self.workers.values().filter_map(|w| w.busy.as_ref()).any(|b| b.id != id && b.cancelled_at.is_none());
        let Some(fl) = self.flights.get(&id) else { return false };
        let limit = if fl.lane == Lane::Solo { self.solo_limit_for(fl) } else { self.check_limit() };
        !others && limit > 0 && fl.thread.is_some_and(|t| t > limit)
    }

    /// Memory that checks leave behind is shed by leaving at a moment when no check is lost by it.
    fn police_idle_memory(&mut self, now: Instant, footprint: u64) {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        if !self.warm_queue.is_empty() || self.workers.values().any(|w| w.warm && w.busy.is_some()) {
            // less what the clients' checks hold: the warm-up's own headers are part of the base
            let clients: u64 = self.flights.values().filter(|fl| fl.running.is_some() && !fl.warm).filter_map(|fl| fl.thread).sum();
            self.warm_base = self.warm_base.max(footprint.saturating_sub(clients));
        }
        let limit = self.idle_limit();
        if !self.over_idle_limit(footprint) {
            self.idle_over_restart_since = None;
            self.idle_release_asked = None;
            return;
        }
        let idle = now.duration_since(*self.idle_over_restart_since.get_or_insert(now));
        if idle >= secs(cfg.memory_idle_exit_s) {
            let why = format!("footprint {} MB is over the idle limit of {} MB with no check running", footprint >> 20, limit >> 20);
            // first the engine lets go of what it can (states, pending reclaims of given-up checks),
            // then the allocator's trim; only then a fresh process (an idle restart: it cuts no check)
            let asked = *self.idle_release_asked.get_or_insert_with(|| {
                shared.counters.release_requests.fetch_add(1, Relaxed);
                let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
                shared.log(format!("{why}: the engine is asked to let go of memory before an idle restart"));
                now
            });
            let reclaiming = self.lost.values().any(|l| self.reclaim_pending(l.id, now));
            let waited = now.duration_since(asked);
            if waited < IDLE_RELEASE_WAIT || reclaiming || (shared.engine.releasing() && waited < RELEASE_DONE_WAIT) {
                return;
            }
            if self.give_back(&why).is_some_and(|fp| !self.over_idle_limit(fp)) {
                self.idle_over_restart_since = None;
                self.idle_release_asked = None;
                return;
            }
            self.restart(
                "idle_memory",
                format!(
                    "footprint {} MB is over the idle limit of {} MB and no check has been running for {:.1} s",
                    footprint >> 20,
                    limit >> 20,
                    idle.as_secs_f64()
                ),
            );
        }
    }

    /// The shared lane's limit per check (`Config::check_limit`), on this machine with the footprint of
    /// the server with nothing running (`idle_base`).
    fn check_limit(&self) -> u64 {
        self.shared.cfg.check_limit(self.ram, self.idle_base)
    }

    /// Before an exit for memory with no check running (`escalate`, `police_memory_plain`), as before an
    /// idle restart (`police_idle_memory`): the engine is asked to let go of memory (states; its pending
    /// reclaims of given-up checks run at once), and the exit waits `IDLE_RELEASE_WAIT`, and while a
    /// reclaim queued for a given-up check has not answered, up to `RECLAIM_EXIT_WAIT`; then the
    /// allocator's trim, and the exit only if the footprint is still over. Whether to go on now. rc9i
    /// soak, lf-bench-9: the server left 1.0 s after giving up a 51 GB check, while its reclaim was
    /// freeing it (live 38 GB to 4.6 GB in that second), with five requests waiting.
    fn released_for_exit(&mut self, now: Instant, why: &str) -> bool {
        let shared = self.shared.clone();
        let asked = *self.exit_release_asked.get_or_insert_with(|| {
            shared.counters.release_requests.fetch_add(1, Relaxed);
            let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
            shared.log(format!("{why}: the engine is asked to let go of memory and to run its reclaims of given-up checks before the server leaves"));
            now
        });
        let waited = now.duration_since(asked);
        let reclaims = self.lost.values().any(|l| lf_core::allocstat::release_held(l.id));
        waited >= IDLE_RELEASE_WAIT
            && !(reclaims && waited < RECLAIM_EXIT_WAIT)
            && !(shared.engine.releasing() && waited < RELEASE_DONE_WAIT)
    }

    /// Requests must not wait long behind memory that only a fresh process gets back: admission held
    /// for memory for `memory_held_restart_s` while requests wait, with more than half the excess over
    /// the soft limit (the hard one without it) held by given-up checks, the server drains
    /// (`memory_drain_s`) and leaves. The rc7 soak: a request held 760 s behind 45 GB of given-up
    /// memory until the running checks happened to finish, and its requeued run 15 min more.
    fn police_held_memory(&mut self, now: Instant, footprint: u64) {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let limit = if cfg.memory_soft_bytes > 0 { cfg.memory_soft_bytes } else { cfg.memory_hard_bytes };
        let waiting = self.queue.len() + self.flights.values().filter(|fl| fl.held_for.is_some()).count();
        let excess = footprint.saturating_sub(limit);
        // what checks tearing down hold comes back without a fresh process
        let mostly_given_up = excess > 0 && self.given_up_bytes.saturating_sub(self.tearing_bytes) > excess / 2;
        let on = cfg.memory_held_restart_s > 0.0 && limit > 0 && cfg.memory_drain_s > 0.0 && self.drain.is_none() && !self.leaving;
        if !(on && waiting > 0 && mostly_given_up && self.admission_hold() == Some("memory")) {
            self.held_by_given_up_since = None;
            return;
        }
        let since = *self.held_by_given_up_since.get_or_insert(now);
        let held = now.duration_since(since);
        if held < secs(cfg.memory_held_restart_s) {
            return;
        }
        self.held_by_given_up_since = None;
        shared.counters.held_memory_drains.fetch_add(1, Relaxed);
        let oldest = self.queue.iter().filter_map(|id| self.flights.get(id)).map(|fl| now.duration_since(fl.held_since)).max().unwrap_or_default();
        let running = self.workers.values().filter(|w| w.busy.is_some()).count();
        self.begin_drain_with(
            "memory",
            now,
            format!(
                "admission has been held for memory for {:.0} s with {waiting} request(s) waiting (the oldest {:.0} s): footprint {} MB is {} MB over the limit of {} MB, of which given-up checks hold {} MB, which only a fresh process gets back; the {running} running check(s) finish first, none is cut (the drain's nominal limit {:.0} s is not a cut), then the server leaves",
                held.as_secs_f64(),
                oldest.as_secs_f64(),
                footprint >> 20,
                excess >> 20,
                limit >> 20,
                self.given_up_bytes >> 20,
                cfg.memory_drain_s
            ),
            true,
        );
    }

    fn police_memory(&mut self, now: Instant, footprint: u64) {
        if self.shared.cfg.memory_drain_s > 0.0 {
            self.escalate(now, footprint);
        } else {
            self.police_memory_plain(now, footprint);
        }
    }

    /// The escalation, from the soft limit on (from the hard limit when there is no soft one). A check
    /// over its own limit has already been stopped by `police_check_memory`; what is left is memory no
    /// check has evidence for, and no check is stopped on a guess: (a) the engine is asked to give
    /// memory back; (b) still above after `memory_release_wait_s` the server drains and leaves for a
    /// fresh process, and what was in flight goes to the next server ("retry"). (c) Above the hard
    /// limit it drains at once, and the check whose own threads touched the most is stopped
    /// (`memory_victim`, by default `largest_or_longest`), as before the per-check rule.
    fn escalate(&mut self, now: Instant, footprint: u64) {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let (limit, name) = match cfg.memory_soft_bytes {
            0 => (cfg.memory_hard_bytes, "hard"),
            soft => (soft, "soft"),
        };
        if limit == 0 {
            return;
        }
        let mut footprint = footprint;
        if footprint > limit && self.pressure.is_none() {
            // before admission is held: what the allocator holds free goes back first
            let why = format!("footprint {} MB is over the {name} limit of {} MB", footprint >> 20, limit >> 20);
            footprint = self.give_back(&why).unwrap_or(footprint);
        }
        let mb = footprint >> 20;
        // At the soft limit, what checks tearing down hold is on its way back (`tearing_down`); the hard
        // limit counts all of it.
        let under_hard = cfg.memory_hard_bytes == 0 || footprint <= cfg.memory_hard_bytes;
        let tearing = if cfg.memory_soft_bytes > 0 && under_hard { self.tearing_bytes } else { 0 };
        if footprint.saturating_sub(tearing) <= limit {
            if let Some(p) = self.pressure.take() {
                let ours = self.drain.as_ref().is_some_and(|d| d.cause == "memory");
                let resumed = if ours && self.drain.take().is_some() { "; checks start again" } else { "" };
                let back = if footprint > limit {
                    format!(" but for the {} MB checks tearing down hold, which comes back", tearing >> 20)
                } else {
                    String::new()
                };
                shared.log(format!(
                    "footprint {mb} MB is back under the {name} limit of {} MB{back} after {:.1} s{resumed}",
                    limit >> 20,
                    now.duration_since(p.since).as_secs_f64()
                ));
            }
            return;
        }
        if self.pressure.is_none() {
            let why = format!("footprint {mb} MB is over the {name} limit of {} MB", limit >> 20);
            let figures = self.decision(&why);
            shared.log(format!("{why}: no new check starts, asking the engine to release memory; {figures}"));
            self.pressure = Some(Pressure { since: now, victim: None, idle_since: None, held: None, idle_runs_waiting: false });
            self.release_allowed_at = now;
        }
        if now >= self.release_allowed_at {
            self.release_allowed_at = now + Duration::from_millis(cfg.shed_cooldown_ms);
            shared.counters.release_requests.fetch_add(1, Relaxed);
            let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
        }
        let busy = self.busy();
        // a given-up check whose memory is still on its way back (teardown, reclaim): no exit for it yet
        let reclaiming = self.lost.values().any(|l| self.reclaim_pending(l.id, now));
        let waiting = self.requests_waiting();
        let under_hard = cfg.memory_hard_bytes == 0 || footprint <= cfg.memory_hard_bytes;
        let Some(p) = self.pressure.as_mut() else { return };
        if !busy {
            // Nothing to cancel and nobody to wait for: the memory is held by the engine itself or by a
            // thread that was given up.
            let idle = now.duration_since(*p.idle_since.get_or_insert(now));
            if waiting && under_hard {
                // Requests wait (queued, or requeued after a stop for memory): they run here, one at a
                // time (`admission_hold`, `release_retries`), not in a fresh process that would take
                // them from the spool and could meet the same stop and exit again (rc9e test_teardown:
                // a requeued check and the given-up one's 353 MB, over the soft limit, a restart loop).
                // Over the hard limit only a fresh process helps; a request in flight at repeated
                // memory exits is answered "killed" once (`Crash::memory_suspect`).
                if !p.idle_runs_waiting {
                    p.idle_runs_waiting = true;
                    shared.log(format!(
                        "footprint {mb} MB is over the {name} limit of {} MB with no check running, but requests wait: the server stays, and they run one at a time while the footprint is under the hard limit",
                        limit >> 20
                    ));
                }
                self.release_retries_idle(footprint);
                return;
            }
            if cfg.memory_idle_exit_s > 0.0 && idle >= secs(cfg.memory_idle_exit_s) && !reclaiming {
                let why = format!("footprint {mb} MB is over the {name} limit of {} MB with no check running", limit >> 20);
                if !self.released_for_exit(now, &why) {
                    return;
                }
                if self.give_back(&why).is_some_and(|fp| fp <= limit) {
                    self.exit_release_asked = None;
                    return;
                }
                self.restart(
                    "memory",
                    format!(
                        "footprint {mb} MB has been over the {name} limit of {} MB for {:.1} s with no check running",
                        limit >> 20,
                        idle.as_secs_f64()
                    ),
                );
            }
            return;
        }
        p.idle_since = None;
        self.exit_release_asked = None;
        if !cfg.memory_soft_drain {
            self.relieve(now, footprint);
            return;
        }
        // Growth toward the abort limit is met by stopping the check that grows, during a drain too:
        // the drain waits for checks to finish, and growth at this pace reaches the abort limit first.
        // So is growth above the hard limit during a drain (outside one, the hard limit sheds and
        // drains below). A footprint that holds still during a drain is left to the drain.
        let over_hard = cfg.memory_hard_bytes > 0 && footprint > cfg.memory_hard_bytes;
        if over_hard && self.drain.is_some() && self.growing() && now >= self.shed_allowed_at {
            let state = format!("footprint {mb} MB is over the hard limit of {} MB", cfg.memory_hard_bytes >> 20);
            self.decision(&state);
            if let Some((id, file)) = self.shed_for_memory(&state) {
                self.shed_allowed_at = now + Duration::from_millis(cfg.shed_cooldown_ms);
                if let Some(p) = self.pressure.as_mut() {
                    p.victim = Some(Victim { id, file, ended: None });
                }
            }
            return;
        }
        if self.drain.is_some() {
            return;
        }
        let Some(p) = self.pressure.as_ref() else { return };
        let (since, victim) = (p.since, p.victim.clone());
        let wait = secs(cfg.memory_release_wait_s);
        let over_hard = cfg.memory_hard_bytes > 0 && footprint > cfg.memory_hard_bytes;
        let state = if over_hard {
            format!("footprint {mb} MB is over the hard limit of {} MB", cfg.memory_hard_bytes >> 20)
        } else {
            format!("footprint {mb} MB is still over the {name} limit of {} MB after {:.1} s", limit >> 20, now.duration_since(since).as_secs_f64())
        };
        let Some(v) = victim else {
            if over_hard {
                if let (Some((id, file)), Some(p)) = (self.shed_for_memory(&state), self.pressure.as_mut()) {
                    p.victim = Some(Victim { id, file, ended: None });
                }
                self.begin_drain(now, state);
            } else if now.duration_since(since) >= wait {
                // under the hard limit no check is stopped, growing or not: the server drains
                self.begin_drain(now, format!("{state}, and no check is over its own limit"));
            }
            return;
        };
        if self.teardown_wait(v.id, now) {
            // admission stays held; the abort limit still applies (`police_memory`)
        } else if self.lost.values().any(|l| l.id == v.id) {
            self.begin_drain(
                now,
                format!("check {} ({}) ignored its cancellation and keeps its memory (footprint {mb} MB)", v.id, v.file),
            );
        } else if over_hard {
            self.begin_drain(now, state);
        } else if self.workers.values().any(|w| w.busy.as_ref().is_some_and(|b| b.id == v.id)) {
            // Still stopping: the kill ladder is at work.
        } else {
            let ended = v.ended.unwrap_or(now);
            if now.duration_since(ended) >= wait {
                self.begin_drain(now, format!("{state}, and cancelling check {} ({}) did not bring it down", v.id, v.file));
            } else if let Some(p) = self.pressure.as_mut() {
                p.victim = Some(Victim { ended: Some(ended), ..v });
            }
        }
    }

    /// Above the soft limit with checks running (`memory_soft_drain` off): no new check starts (the
    /// admission hold), and the server does not leave while checks run, which would throw away their
    /// work. A check is stopped, and runs again in the server (heavy lane, then solo lane), only at the
    /// hard limit: while the footprint grows above it, and once per `memory_release_wait_s` while it
    /// holds still there; the abort limit is `police_abort`'s. The victim: by reservation, the most
    /// recently started first (`victim_by_reservation`). A check alone in the solo lane answers to its own limit
    /// (`police_check_memory`) and the abort limit, not to these.
    /// A given-up thread that keeps its memory leads to a drain over the hard limit or while the
    /// footprint grows; else admission stays held and the running checks finish (`Pressure::held`).
    fn relieve(&mut self, now: Instant, footprint: u64) {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let mb = footprint >> 20;
        let Some(p) = self.pressure.as_ref() else { return };
        let (since, victim) = (p.since, p.victim.clone());
        // a drain for another cause (memory held by given-up checks): the abort limit still applies
        if self.drain.is_some() {
            return;
        }
        let over_hard = cfg.memory_hard_bytes > 0 && footprint > cfg.memory_hard_bytes;
        // A given-up thread that keeps its memory: leaving for a fresh process gets the memory back but
        // costs every running check (run again in the next server, admitted in stages). Under the hard
        // limit and not growing, the memory it holds costs nothing more: admission stays held, the
        // running checks finish (growth among them is met as before), and the server leaves when
        // nothing runs (`memory_idle_exit_s`) or at the abort limit. Over the hard limit, or growing,
        // the server does not leave either (soak rc9b, lf-bench-7: that drain stopped no further check
        // while 13 grew on to the abort limit): once the given-up check's memory is back (its teardown
        // and reclaim) or the abort limit is near, the next check is stopped, one at a time.
        if let Some(v) = &victim {
            if let Some(given_up) = self.lost.values().find(|l| l.id == v.id).map(|l| l.since) {
                // the footprint's rate still counts the growth that got the check cancelled for a
                // while: growth is weighed once `memory_release_wait_s` has passed since the give-up
                let growing = self.growing();
                if growing && !over_hard && now.duration_since(given_up) < secs(cfg.memory_release_wait_s) {
                    return;
                }
                if (over_hard || growing) && self.reclaim_pending(v.id, now) {
                    return;
                }
                if over_hard || growing {
                    let state = if over_hard { "over the hard limit" } else { "growing" };
                    shared.log(format!(
                        "check {} ({}) ignored its cancellation and keeps its memory (footprint {mb} MB, {state}): the server stays; the next check is stopped if the footprint calls for it",
                        v.id, v.file
                    ));
                    if let Some(p) = self.pressure.as_mut() {
                        p.victim = None;
                        p.held = Some((v.id, v.file.clone()));
                    }
                    // on to the choice of the next check, below
                } else {
                    let running = self.workers.values().filter(|w| w.busy.is_some()).count();
                    shared.log(format!(
                        "check {} ({}) ignored its cancellation and keeps its memory (footprint {mb} MB, under the hard limit of {} MB and not growing): no new check starts; the {running} running checks go on, and the server leaves when none runs or at the abort limit; over the hard limit or growing, the next check is stopped",
                        v.id,
                        v.file,
                        cfg.memory_hard_bytes >> 20
                    ));
                    if let Some(p) = self.pressure.as_mut() {
                        p.victim = None;
                        p.held = Some((v.id, v.file.clone()));
                    }
                    return;
                }
            } else if self
                .workers.values().any(|w| w.busy.as_ref().is_some_and(|b| b.id == v.id && b.cancelled_at.is_some_and(|t| now.duration_since(t) < REASSESS)))
            {
                // the last check stopped is still stopping: its memory comes back first, for up to
                // `REASSESS`, after which the choice is made again
                return;
            }
        }
        // A given-up check held over the hard limit no longer drains the server: its memory comes back
        // by its reclaim, and growth is met by stopping running checks, below.
        if let Some((id, _)) = self.pressure.as_ref().and_then(|p| p.held.clone()) {
            if over_hard && self.reclaim_pending(id, now) {
                return;
            }
        }
        if now < self.shed_allowed_at {
            return;
        }
        // over the hard limit but coming down (the memory of the checks stopped so far coming back):
        // the next check is stopped only if it stops coming down there
        if over_hard && self.footprint_rate.bytes_s() < -GROWING_BYTES_S {
            return;
        }
        let wait = secs(cfg.memory_release_wait_s);
        let waited = now.duration_since(since) >= wait;
        let growing = self.growing();
        let flat_hard = over_hard && !growing && waited;
        // Checks are stopped only at the limits, on the footprint: over the hard limit while it grows,
        // and once per `memory_release_wait_s` while it holds still there (the abort limit is
        // `police_abort`'s). No stop on a projection (the abort horizon, the hard limit in sight, a
        // check's growth over the stop path's latency): rc9i on lf-bench-3b and lf-bench-9, they cut
        // heavy checks that stock answers (fa81dd9dc4ca: stopped at 7.9 GB "grows by 310 MB/s" while
        // other checks held most of a 47.7 GB footprint), where the stock harness kills only the
        // largest process past 48 GB.
        let at_limit = (over_hard && growing) || flat_hard;
        if !at_limit {
            return;
        }
        let rate = self.footprint_rate.bytes_s() / (1u64 << 20) as f64;
        let state = format!("footprint {mb} MB is over the hard limit of {} MB (growing by {rate:.0} MB/s)", cfg.memory_hard_bytes >> 20);
        self.decision(&state);
        let victim = self.shed_for_memory_in(&state, true);
        // reassessed every `REASSESS` (the stopped check's memory comes back meanwhile)
        let cooldown = Duration::from_millis(cfg.shed_cooldown_ms);
        let pause = if flat_hard { wait.max(cooldown).max(REASSESS) } else { cooldown.max(REASSESS) };
        self.shed_allowed_at = now + pause;
        if let (Some((id, file)), Some(p)) = (victim, self.pressure.as_mut()) {
            p.victim = Some(Victim { id, file, ended: None });
        }
    }

    /// Cancels the check the memory policy picks (above the hard limit), answered as
    /// `memory_victim_answer` says. None when the policy picks none.
    fn shed_for_memory(&mut self, cause: &str) -> Option<(u64, String)> {
        self.shed_for_memory_in(cause, false)
    }

    /// `shed_for_memory`; `spare_solo`: not a check alone in the solo lane.
    fn shed_for_memory_in(&mut self, cause: &str, _spare_solo: bool) -> Option<(u64, String)> {
        let running = self.running_info(Instant::now());
        // By reservation, the most recently started first (`victim_by_reservation`); without figures, the memory
        // policy's choice.
        let allowed: Vec<u64> = running.iter().map(|c| c.id).collect();
        let (id, choice) = match self.victim_by_reservation(&allowed, false) {
            Reach::Pick(id, choice) => (id, choice),
            Reach::NoFigures => ((self.shared.memory_victim)(&running)?, "the memory policy's choice (the largest by its own threads)".to_string()),
            Reach::NoneKnown(why) => {
                self.no_victim(cause, &why);
                return None;
            }
        };
        // the decision of this choice (a caller may have recorded an earlier one)
        self.decision(cause);
        if let Some(d) = self.last_decision.take() {
            self.last_decision = Some(d.with("victim", id).with("choice", choice.as_str()));
        }
        let cause = &format!("{cause} ({choice})");
        let info = running.iter().find(|c| c.id == id)?;
        let file = info.file.clone();
        let (why, answer) = self.memory_why(id);
        let own = match self.flights.get(&id) {
            Some(fl) if fl.thread.is_some() => format!(", {}{}", memory_detail(info.mem_bytes, None), self.own_text(fl)),
            _ => format!(", {}", memory_detail(info.mem_bytes, info.thread_bytes)),
        };
        let used: Vec<(u64, Option<u64>)> = running.iter().map(|c| (c.id, c.mem_bytes)).collect();
        let figures = self.memory_figures(&used);
        self.shared.counters.sheds.fetch_add(1, Relaxed);
        self.shared.log(format!("{cause}: cancelled check {id} ({file}{own}); {answer}; {figures}"));
        if let Some(fl) = self.flights.get_mut(&id) {
            fl.events |= MEMORY_VICTIM;
        }
        self.cancel_flight(id, why);
        Some((id, file))
    }

    fn begin_drain(&mut self, now: Instant, why: String) {
        self.begin_drain_for("memory", now, why)
    }

    /// Over the abort limit: every running check that grows by its own threads is stopped at once (no
    /// cool-down, no floor), or the largest when none grows, and the engine is asked to let go of
    /// memory now (its pending reclaims of given-up checks run at once). The server leaves only when
    /// nothing stoppable is left (no running check, none being stopped, no reclaim pending) or past
    /// the abort limit plus `abort_margin`, short of the system's out-of-memory killer. Soaks rc9 and
    /// rc9b: in none of 8 memory exits had the fastest-growing check been stopped before the exit.
    fn police_abort(&mut self, now: Instant, fp: u64) {
        let shared = self.shared.clone();
        let abort = shared.cfg.memory_abort_bytes;
        let margin = abort_margin_of(&shared);
        let why = format!("footprint {} MB is over the abort limit of {} MB", fp >> 20, abort >> 20);
        let uncancelled: Vec<u64> = self.workers.values().filter_map(|w| w.busy.as_ref()).filter(|b| b.cancelled_at.is_none()).map(|b| b.id).collect();
        let stopping = self.workers.values().filter_map(|w| w.busy.as_ref()).any(|b| b.cancelled_at.is_some());
        let reclaiming = self.lost.values().any(|l| lf_core::allocstat::release_held(l.id) && !check_threads(l.id).is_empty());
        if fp > abort.saturating_add(margin) || (uncancelled.is_empty() && !stopping && !reclaiming) {
            let left = if fp > abort.saturating_add(margin) {
                format!("{why}, and past its margin of {} MB (the machine has {} MB)", margin >> 20, platform::physical_memory_bytes() >> 20)
            } else {
                format!("{why}, and nothing that could be stopped or reclaimed is left")
            };
            let figures = self.decision(&left);
            self.restart("memory", format!("{left}; {figures}"));
            return;
        }
        let first = self.over_abort_since.is_none();
        self.over_abort_since.get_or_insert(now);
        let state = format!("{why} (margin {} MB to the exit)", margin >> 20);
        if first {
            let figures = self.decision(&state);
            shared.log(format!(
                "{state}: the largest running check by its own figure is stopped, one at a time, the engine lets go of memory and runs its reclaims; the server leaves only when nothing can be stopped or reclaimed, or past the margin; {figures}"
            ));
        }
        // by reservation (`victim_by_reservation`), one at a time; at the abort limit, failing that, the
        // most recently started check that holds a share worth stopping it for
        if !uncancelled.is_empty() && !stopping {
            match self.victim_by_reservation(&uncancelled, true) {
                Reach::Pick(id, choice) => {
                    self.stop_for_memory(id, &format!("{state} ({choice})"));
                }
                Reach::NoFigures => {
                    let running = self.running_info(now);
                    if let Some(id) = (shared.memory_victim)(&running) {
                        self.stop_for_memory(id, &format!("{state} (the memory policy's choice)"));
                    }
                }
                Reach::NoneKnown(why) => {
                    self.no_victim(&state, &why);
                    return;
                }
            }
        }
        shared.counters.release_requests.fetch_add(1, Relaxed);
        let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
    }

    /// Seconds from deciding to stop a check to having its memory back: the memory poll, the cancel
    /// grace and the median measured time a check stopped for memory takes to end (`stop_latency_s`),
    /// 2 to `STOP_LATENCY_MAX_S`.
    fn stop_latency(&self) -> f64 {
        let cfg = &self.shared.cfg;
        (cfg.memory_poll_ms as f64 / 1000.0 + cfg.cancel_grace_s.max(0.0) + self.stop_latency_s).clamp(2.0, STOP_LATENCY_MAX_S)
    }

    /// A check's own sustained growth, bytes per second (`Rate::sustained_bytes_s`, scaled).
    fn own_rate(&self, fl: &Flight) -> f64 {
        fl.thread_rate.sustained_bytes_s().max(0.0) * self.rate_scale()
    }

    /// Cancels check `id` for memory, answered as `memory_why` says; whether it was in flight.
    fn stop_for_memory(&mut self, id: u64, cause: &str) -> bool {
        let Some(fl) = self.flights.get(&id) else { return false };
        let (file, own) = (fl.req.file_name.clone(), self.own_text(fl));
        let (why, answer) = self.memory_why(id);
        self.shared.counters.sheds.fetch_add(1, Relaxed);
        self.shared.log(format!("{cause}: cancelled check {id} ({file}{own}); {answer}"));
        if let Some(fl) = self.flights.get_mut(&id) {
            fl.events |= MEMORY_VICTIM;
        }
        self.cancel_flight(id, why)
    }

    /// The victim at the hard and abort limits, progress first: among the running checks not being
    /// stopped (in `allowed`), the most recently started one whose own figure is over what it was
    /// granted (`granted`); if none, the most recently started one. Never the oldest check while it is
    /// within what it was granted, nor a solo check within its own limit while others run beside it
    /// (they are cut first), nor one that holds less than `victim_size` (it gives nothing back: rc9i,
    /// checks at 6 MB stopped again and again). `emergency` (the abort limit): failing those, the most
    /// recently started that holds `victim_size`, protected or not: a stop beats the system's
    /// out-of-memory killer. A cut loses a check's progress; the newest has the least to lose
    /// (rc9k, lf-bench-3b: the largest-first rule cut fa81dd9dc4ca 7 times, 92ea48271bf6 3 times, while
    /// small newcomers ran on).
    fn victim_by_reservation(&self, allowed: &[u64], emergency: bool) -> Reach {
        struct Row {
            id: u64,
            started: Instant,
            own: u64,
            granted: u64,
            protected: bool,
            /// Stopped for memory `SPARE_AFTER_STOPS` times or more: chosen after every check stopped fewer times.
            spared: bool,
        }
        let running: Vec<(u64, Instant, Option<u64>)> = self
            .workers
            .values()
            .filter_map(|w| w.busy.as_ref())
            .filter(|b| b.cancelled_at.is_none())
            .filter_map(|b| self.flights.get(&b.id).and_then(|fl| fl.running.map(|(_, at)| (b.id, at, fl.thread))))
            .collect();
        if running.iter().all(|r| r.2.is_none()) && !self.counts_by_thread() {
            return Reach::NoFigures;
        }
        let oldest = running.iter().min_by_key(|r| (r.1, r.0)).map(|r| r.0);
        let others = running.len() > 1;
        let rows: Vec<Row> = running
            .iter()
            .filter(|r| allowed.contains(&r.0))
            .filter_map(|&(id, started, own)| {
                let fl = self.flights.get(&id)?;
                let own = own?;
                let granted = self.granted(fl);
                let solo_within = fl.lane == Lane::Solo && own <= self.solo_limit_for(fl) && others;
                let oldest_within = Some(id) == oldest && own <= granted;
                Some(Row { id, started, own, granted, protected: solo_within || oldest_within, spared: fl.mem_stops >= SPARE_AFTER_STOPS })
            })
            .collect();
        let floor = self.victim_size();
        // The most recently started, after every check stopped fewer than `SPARE_AFTER_STOPS` times: a retry,
        // being started last, was otherwise the newest again and again (rc9o4 at production's settings,
        // lf-bench-7: 10-15 GB checks that stock answers in 100-880 s cut 3 times each, then timed out).
        let newest = |pred: &dyn Fn(&Row) -> bool| {
            rows.iter().filter(|r| r.own >= floor && pred(r)).max_by_key(|r| (!r.spared, r.started, r.id))
        };
        // What the footprint is over the hard limit (0 at the abort limit, where any check may go).
        let excess = {
            let (fp, hard) = (self.shared.footprint_bytes.load(Relaxed), self.shared.cfg.memory_hard_bytes);
            if emergency || hard == 0 { 0 } else { fp.saturating_sub(hard) }
        };
        // A protected check (a solo check within its own limit) over its grant by at least the excess
        // explains it: a check beside it is stopped only if that covers the excess (rc9o3 lf-bench-3b
        // and production rc9n: checks of 1.1-1.2 GB a little over their 1 GB grants were cut beside a
        // growing 17-20 GB solo check).
        let protected_over: u64 = rows.iter().filter(|r| r.protected).map(|r| r.own.saturating_sub(r.granted)).sum();
        let need_cover = excess > 0 && protected_over >= excess;
        if let Some(r) = newest(&|r| !r.protected && r.own > r.granted && (!need_cover || r.own >= excess)) {
            return Reach::Pick(r.id, format!("the most recently started check over its reservation (own {}, granted {})", gb_text(r.own), gb_text(r.granted)));
        }
        // None over its reservation (a protected check is, or the memory is no check's): a check is
        // stopped only if what it holds covers what the footprint is over the hard limit. Production
        // rc9n, l2s-lean-3: small checks (0.6-0.8 GB) were cut beside a protected 17-19 GB solo check,
        // freeing nothing that mattered and losing their work; admission stays held over the hard
        // limit, so they finish and the footprint comes down (the abort limit is still `police_abort`'s).
        if let Some(r) = newest(&|r| !r.protected && r.own >= excess) {
            return Reach::Pick(r.id, format!("the most recently started check, none being over its reservation (own {}, granted {})", gb_text(r.own), gb_text(r.granted)));
        }
        if emergency {
            if let Some(r) = newest(&|_| true) {
                return Reach::Pick(r.id, format!("at the abort limit, the most recently started check that holds a share (own {}, granted {})", gb_text(r.own), gb_text(r.granted)));
            }
        }
        let largest = rows.iter().map(|r| r.own).max();
        Reach::NoneKnown(format!(
            "no check that may be stopped holds {} or more by its own figure, or covers the {} MB over the hard limit while none is over its reservation (the oldest within its reservation and a solo check within its own limit beside others are kept; the largest {})",
            mb_text(Some(floor)),
            excess >> 20,
            mb_text(largest)
        ))
    }

    /// The least own figure of a check stopped as "the largest" (`VICTIM_MIN_BYTES`, `VICTIM_SHARE`).
    fn victim_size(&self) -> u64 {
        VICTIM_MIN_BYTES.max(self.shared.footprint_bytes.load(Relaxed) / VICTIM_SHARE)
    }

    /// Whether this host counts memory by check (a running check has a per-thread figure, or the
    /// allocator counts live bytes per tag).
    fn counts_by_thread(&self) -> bool {
        self.shared.live_bytes.is_some() || self.flights.values().any(|fl| fl.running.is_some() && fl.thread.is_some())
    }

    /// The footprint less what the running checks hold by their own figures and the given-up checks
    /// hold; None where the host does not count memory by check.
    fn unattributed_bytes(&self) -> Option<u64> {
        if !self.counts_by_thread() {
            return None;
        }
        let (own, stopping) = (self.running_own_bytes(), self.stopping_bytes());
        Some(
            self.shared
                .footprint_bytes
                .load(Relaxed)
                .saturating_sub(own)
                .saturating_sub(stopping)
                .saturating_sub(self.ending_bytes)
                .saturating_sub(self.given_up_bytes),
        )
    }

    /// What the running checks hold by their own figures.
    fn running_own_bytes(&self) -> u64 {
        self.flights.values().filter(|fl| fl.running.is_some()).filter_map(|fl| fl.thread).sum()
    }

    /// What checks being stopped hold (cancelled, their engine call not returned, not given up yet): no
    /// longer in the table of running checks (`cancel_flight`), and before zeroown counted by nothing,
    /// so their memory read as unattributed until their give-up or end. By the allocator's count, else
    /// their own figure at the cancel.
    fn stopping_bytes(&self) -> u64 {
        let lost: HashSet<u64> = self.lost.values().map(|l| l.id).collect();
        self.workers
            .values()
            .filter_map(|w| w.busy.as_ref())
            .filter(|b| b.cancelled_at.is_some() && !lost.contains(&b.id) && !self.flights.get(&b.id).is_some_and(|fl| fl.running.is_some()))
            .map(|b| match &self.shared.live_bytes {
                Some(live) => read_live(live, b.id),
                None => b.held.map_or(0, |h| h.0),
            })
            .sum()
    }

    /// Where the memory no check accounts for is (`unattributed_bytes`), by the allocator's statistics:
    /// live blocks of no counted tag (released tags: the engine's kept states and caches, what finished
    /// checks left; blocks in pages of exited threads), free blocks inside pages in use (not given back
    /// until the page empties), and the rest of the footprint, which is not the allocator's live memory
    /// (the image, glibc, free pages not purged yet, large mappings cached).
    fn unattributed_json(&self) -> Json {
        let Some(un) = self.unattributed_bytes() else { return Json::Null };
        let fp = self.shared.footprint_bytes.load(Relaxed);
        let tagged = self.running_own_bytes() + self.stopping_bytes() + self.ending_bytes + self.given_up_bytes;
        let mut j = Json::obj().with("bytes", un).with("idle_base_bytes", self.idle_base);
        let stats = self.shared.give_back.as_ref().and_then(|g| catch_unwind(AssertUnwindSafe(|| (g.stats)())).unwrap_or(None));
        if let Some(st) = stats {
            let b = |k: &str| st.get(k).and_then(Json::as_u64).unwrap_or(0);
            let live = b("live_bytes");
            if live > 0 {
                j = j
                    .with("untagged_live_bytes", live.saturating_sub(tagged))
                    .with("free_in_use_bytes", b("free_in_use_bytes"))
                    .with("abandoned_live_bytes", b("abandoned_live_bytes"))
                    .with("glibc_bytes", b("glibc_os_bytes"))
                    .with("not_live_bytes", fp.saturating_sub(live).saturating_sub(b("free_in_use_bytes")));
            }
        }
        j
    }

    /// No check is stopped for memory, for want of one that holds a known share: the engine lets go of
    /// memory now (its pending reclaims of given-up checks run at once), and the log says where the
    /// footprint is (at most every `NO_VICTIM_LOG_EVERY`).
    fn no_victim(&mut self, cause: &str, why: &str) {
        let shared = self.shared.clone();
        shared.counters.no_victim.fetch_add(1, Relaxed);
        self.decision(cause);
        if let Some(d) = self.last_decision.take() {
            self.last_decision = Some(d.with("victim", Json::Null).with("choice", why));
        }
        shared.counters.release_requests.fetch_add(1, Relaxed);
        let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
        // and what the allocator holds free goes back at once (at most every `TRIM_EVERY`): with no
        // check to stop, the free part of the unattributed memory is what can come back (rc9j,
        // lf-bench-9: over the hard limit 16 times, unattributed up to 51 of 54 GB)
        let _ = self.give_back(&format!("{cause}: no check to stop"));
        let now = Instant::now();
        if self.no_victim_logged.is_some_and(|t| now.duration_since(t) < NO_VICTIM_LOG_EVERY) {
            return;
        }
        self.no_victim_logged = Some(now);
        let fp = shared.footprint_bytes.load(Relaxed);
        let own = self.running_own_bytes() + self.stopping_bytes() + self.ending_bytes;
        let given_up = self.given_up_bytes;
        let unattributed = self.unattributed_bytes().unwrap_or(0);
        let parts = self.unattributed_json();
        let alloc = shared.give_back.as_ref().and_then(|g| catch_unwind(AssertUnwindSafe(|| (g.stats)())).unwrap_or(None));
        let alloc = alloc.map_or(String::new(), |st| {
            let mb = |k: &str| st.get(k).and_then(Json::as_u64).unwrap_or(0) >> 20;
            format!(
                "; the allocator: live {} MB, of which {} MB in pages of exited or parked threads, free in used pages {} MB",
                mb("live_bytes"),
                mb("abandoned_live_bytes"),
                mb("free_in_use_bytes")
            )
        });
        let figures = self.memory_figures(&[]);
        shared.log(format!(
            "{cause}: no check is cut ({why}); the engine lets go of memory and runs its reclaims, the allocator gives back what is free; footprint {} MB: running and stopping checks hold {} MB by their own figures, given-up checks {} MB, unattributed {} MB ({parts}){alloc}; {figures}",
            fp >> 20,
            own >> 20,
            given_up >> 20,
            unattributed >> 20
        ));
    }

    /// The checks that drove the footprint to a memory exit, for the journal: the running ones (also
    /// those being stopped for memory) whose own threads grow within `CLOSE_RATES` of the fastest
    /// grower; with none growing, the largest by its own threads; and given-up checks whose threads
    /// still hold memory. Empty where the host does not count memory by thread: then every check in
    /// flight is struck, as before.
    fn memory_drivers(&self) -> Vec<(u64, String)> {
        let mut rows: Vec<(u64, f64, u64)> = Vec::new();
        for b in self.workers.values().filter_map(|w| w.busy.as_ref()) {
            let Some(fl) = self.flights.get(&b.id).filter(|fl| !fl.warm) else { continue };
            let Some(held) = fl.thread else { return Vec::new() };
            rows.push((b.id, fl.thread_rate.sustained_bytes_s().max(fl.thread_rate.bytes_s()) * self.rate_scale(), held));
        }
        let mut out = Vec::new();
        let max = rows.iter().map(|r| r.1).fold(0.0, f64::max);
        if max > GROWING_BYTES_S {
            for r in rows.iter().filter(|r| r.1 >= max * CLOSE_RATES) {
                out.push((r.0, format!("growing by {:.0} MB/s", r.1 / 1048576.0)));
            }
        } else if let Some(r) = rows.iter().filter(|r| r.2 >= VICTIM_MIN_BYTES).max_by_key(|r| r.2) {
            out.push((r.0, format!("the largest, {}", gb_text(r.2))));
        }
        for l in self.lost.values() {
            let held = self.given_up_held.get(&l.id).map_or(0, |g| g.live.map_or(g.bytes, |(_, n)| n));
            if held >= DRIVER_GIVEN_UP_BYTES && !out.iter().any(|(id, _)| *id == l.id) {
                out.push((l.id, format!("given up, holding {}", gb_text(held))));
            }
        }
        out
    }

    fn begin_drain_for(&mut self, cause: &'static str, now: Instant, why: String) {
        self.begin_drain_with(cause, now, why, false)
    }

    /// `begin_drain_for`; `no_cut`: the drain waits for every running check, past its deadline too.
    fn begin_drain_with(&mut self, cause: &'static str, now: Instant, why: String, no_cut: bool) {
        if self.drain.is_some() || self.stop_started.is_some() || self.leaving {
            return;
        }
        let limit = secs(self.shared.cfg.memory_drain_s);
        let figures = self.decision(&why);
        let latest = if no_cut { "none is cut".to_string() } else { format!("in {:.0} s at the latest", limit.as_secs_f64()) };
        self.shared.log(format!("{why}: no new check starts; leaving with status {} when the running checks have finished, {latest}; {figures}", crate::watchdog::EXIT_RESTART));
        self.drain = Some(Drain { since: now, deadline: now + limit, cause, no_cut, past_deadline_logged: false });
    }

    /// Ends a drain: when nothing runs any more, or at its deadline.
    fn end_drain(&mut self, now: Instant) {
        let Some(d) = self.drain.as_ref().map(|d| Drain { since: d.since, deadline: d.deadline, cause: d.cause, no_cut: d.no_cut, past_deadline_logged: d.past_deadline_logged }) else { return };
        let running = self.workers.values().filter(|w| w.busy.is_some()).count();
        if running > 0 && now < d.deadline {
            return;
        }
        // A drain for held memory never cuts a running check (rc9j, lf-bench-2: admission held 120 s behind
        // 12 GB of given-up memory, the drain left 60 s later cutting 5 running checks, and
        // c13a1e143f33_search2 missed its deadline). Past its deadline it goes on waiting: no new check
        // starts, the running ones finish or are stopped by the hard and abort limits only, and the
        // server leaves when none runs (an idle exit).
        if running > 0 && d.no_cut {
            if let Some(dr) = self.drain.as_mut().filter(|dr| !dr.past_deadline_logged) {
                dr.past_deadline_logged = true;
                self.shared.log(format!(
                    "the drain for memory is past its deadline with {running} check(s) running: they are not cut; the server leaves when none runs, and the hard and abort limits apply meanwhile"
                ));
            }
            return;
        }
        // Past its deadline with checks still running, a drain for memory does not leave while a check
        // that could be stopped grows (soaks rc9/rc9b: two drains left with a stoppable grower
        // running): what grows is stopped, and the drain waits for it to end. Only checks that hold
        // still are cut, as before (an exit that cuts running checks, counted as such).
        if running > 0 && d.cause == "memory" {
            let growers: Vec<(f64, u64)> = self
                .workers
                .values()
                .filter_map(|w| w.busy.as_ref())
                .filter(|b| b.cancelled_at.is_none())
                .filter_map(|b| self.flights.get(&b.id).filter(|fl| fl.thread.is_some()).map(|fl| (self.own_rate(fl), b.id)))
                .filter(|(r, _)| *r > GROWING_BYTES_S)
                .collect();
            for (rate, id) in &growers {
                self.stop_for_memory(*id, &format!("the drain is past its deadline: check {id} grows by {:.0} MB/s and is stopped before the server leaves", rate / 1048576.0));
            }
            let stopping = self.workers.values().filter_map(|w| w.busy.as_ref()).any(|b| b.cancelled_at.is_some() && matches!(b.why, Some(Why::Memory(_) | Why::MemoryRetry)));
            if !growers.is_empty() || stopping {
                return;
            }
        }
        let waited = now.duration_since(d.since).as_secs_f64();
        let mb = self.shared.footprint_bytes.load(Relaxed) >> 20;
        let cause = d.cause;
        let why = if running == 0 {
            format!("footprint {mb} MB, no check running {waited:.1} s after admission stopped")
        } else {
            format!("footprint {mb} MB, {running} checks still running {waited:.1} s after admission stopped")
        };
        if cause == "memory" {
            // before the server leaves for memory: what the allocator holds free goes back, and a
            // footprint back under the limit that started the drain lets checks start again
            let cfg = &self.shared.cfg;
            let limit = if cfg.memory_soft_bytes > 0 { cfg.memory_soft_bytes } else { cfg.memory_hard_bytes };
            if let Some(fp) = self.give_back(&format!("{why}, before leaving for memory")) {
                if limit > 0 && fp <= limit && running == 0 {
                    self.shared.log(format!(
                        "footprint {} MB is under the limit of {} MB after the allocator gave memory back: the server does not leave; checks start again",
                        fp >> 20,
                        limit >> 20
                    ));
                    self.drain = None;
                    self.pressure = None;
                    return;
                }
            }
        }
        let why = if cause == "memory" { why } else { format!("after a {cause}: {why}") };
        self.restart(cause, why);
    }

    /// The allocator gives every free page back to the system now (`ServerOptions::give_back`), at
    /// most once per `TRIM_EVERY`: on memory pressure before admission is held, before the server
    /// leaves for memory, and when it goes idle. Logs what it gave back; returns the footprint read
    /// after it, or `None` when there is no give-back or one ran less than `TRIM_EVERY` ago.
    fn give_back(&mut self, why: &str) -> Option<u64> {
        let g = self.shared.give_back.clone()?;
        let now = Instant::now();
        if self.trims.last.is_some_and(|t| now.duration_since(t) < TRIM_EVERY) {
            return None;
        }
        self.trims.last = Some(now);
        let shared = self.shared.clone();
        let before = shared.footprint_bytes.load(Relaxed);
        let bytes = catch_unwind(AssertUnwindSafe(|| (g.trim)())).unwrap_or(0);
        let took = now.elapsed();
        self.trims.runs += 1;
        self.trims.bytes += bytes;
        let after = catch_unwind(AssertUnwindSafe(|| (shared.footprint)())).unwrap_or(None).map(|own| {
            let fp = own.saturating_add(shared.external_bytes.load(Relaxed));
            shared.footprint_bytes.store(fp, Relaxed);
            fp
        });
        let stats = catch_unwind(AssertUnwindSafe(|| (g.stats)())).unwrap_or(None);
        shared.log(format!(
            "{why}: the allocator gave back {} (lr_alloc_trim) in {} ms; footprint {} MB, now {}{}",
            mb_text(Some(bytes)),
            took.as_millis(),
            before >> 20,
            after.map_or("unknown".to_string(), |f| format!("{} MB", f >> 20)),
            stats.as_ref().map(|s| format!("; {}", alloc_text(s))).unwrap_or_default()
        ));
        self.trims.last_json = Some(
            Json::obj()
                .with("at", platform::rfc3339(platform::now_ms()))
                .with("why", why)
                .with("bytes", bytes)
                .with("ms", took.as_millis() as u64)
                .with("footprint_before_bytes", before)
                .with("footprint_after_bytes", after),
        );
        after
    }

    /// Without the escalation: the soft limit only holds admission, above the hard limit one check is
    /// cancelled per cool-down, and the server leaves only when memory is held with nothing running.
    fn police_memory_plain(&mut self, now: Instant, footprint: u64) {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let cooldown = Duration::from_millis(cfg.shed_cooldown_ms);
        let over = |f: u64| (cfg.memory_soft_bytes > 0 && f > cfg.memory_soft_bytes, cfg.memory_hard_bytes > 0 && f > cfg.memory_hard_bytes);
        let (mut over_soft, mut over_hard) = over(footprint);
        let mut footprint = footprint;
        if (over_soft || over_hard) && !self.trims.plain_over {
            // before admission is held (and a check cancelled): what the allocator holds free goes back
            let (limit, name) = if over_hard { (cfg.memory_hard_bytes, "hard") } else { (cfg.memory_soft_bytes, "soft") };
            if let Some(fp) = self.give_back(&format!("footprint {} MB is over the {name} limit of {} MB", footprint >> 20, limit >> 20)) {
                footprint = fp;
                (over_soft, over_hard) = over(fp);
            }
        }
        self.trims.plain_over = over_soft || over_hard;
        if (over_soft || over_hard) && now >= self.release_allowed_at {
            self.release_allowed_at = now + cooldown;
            shared.counters.release_requests.fetch_add(1, Relaxed);
            let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.release_memory()));
        }
        if !over_hard || self.busy() {
            self.idle_over_hard_since = None;
            self.exit_release_asked = None;
            if over_hard && now >= self.shed_allowed_at {
                let cause = format!("footprint {} MB is over the hard limit of {} MB", footprint >> 20, cfg.memory_hard_bytes >> 20);
                if self.shed_for_memory(&cause).is_some() {
                    self.shed_allowed_at = now + cooldown;
                }
            }
            return;
        }
        // Above the hard limit with nothing left to cancel: the memory is held by the engine itself (or
        // by a thread that was given up) and will not come back. Nothing new starts (a check would only
        // get cancelled), requests wait, and only a fresh process helps.
        let since = *self.idle_over_hard_since.get_or_insert(now);
        let idle = now.duration_since(since);
        if cfg.memory_idle_exit_s > 0.0 && idle >= secs(cfg.memory_idle_exit_s) {
            let why = format!("footprint {} MB is over the hard limit of {} MB with no check running", footprint >> 20, cfg.memory_hard_bytes >> 20);
            if !self.released_for_exit(now, &why) {
                return;
            }
            if self.give_back(&why).is_some_and(|fp| fp <= cfg.memory_hard_bytes) {
                self.idle_over_hard_since = None;
                self.exit_release_asked = None;
                return;
            }
            self.restart(
                "memory",
                format!(
                    "footprint {} MB has been over the hard limit of {} MB for {:.1} s with no check running",
                    footprint >> 20,
                    cfg.memory_hard_bytes >> 20,
                    idle.as_secs_f64()
                ),
            );
        }
    }

    fn read_capacity(&mut self, cfg: &Config) {
        let Some(path) = &cfg.capacity_file else { return };
        let file = std::fs::read_to_string(path).ok().and_then(|t| Json::parse(&t).ok());
        let member = |key: &str| file.as_ref().and_then(|j| j.get(key).and_then(Json::as_str).map(str::to_string));
        let level = member(&cfg.capacity_key);
        let held = self.capacity_holds();
        self.capacity = match level.as_deref() {
            Some("critical") => Level::Critical,
            Some("high") => Level::High,
            Some(_) => Level::Ok,
            // A missing or unreadable file must not stop the service; `status` shows the error count.
            None => {
                self.capacity_read_errors += 1;
                Level::Ok
            }
        };
        self.capacity_text = level.unwrap_or_else(|| "unreadable".to_string());
        // A check that waits in the queue for this is otherwise invisible in the log.
        if held != self.capacity_holds() {
            self.shared.log(if held {
                format!("capacity level \"{}\": checks start again", self.capacity_text)
            } else {
                format!("capacity level \"{}\": no new check starts ({} queued)", self.capacity_text, self.queue.len())
            });
        }
        // A file that cannot be read says nothing about the disk: the level stays as it was.
        if file.is_some() {
            let disk = member(&cfg.capacity_disk_key).unwrap_or_else(|| "ok".to_string());
            if disk != self.disk_text {
                let (was, is) = (self.disk_text != "ok", disk != "ok");
                self.disk_text = disk;
                if was != is {
                    let shared = &self.shared;
                    shared.log(if is {
                        format!("disk level \"{}\": cache writes stop, the store shrinks to half", self.disk_text)
                    } else {
                        "disk level \"ok\": cache writes resume".to_string()
                    });
                    shared.writer.push(WriteOp::DiskWarning(is));
                    let _ = catch_unwind(AssertUnwindSafe(|| shared.engine.pause_store_writes(is)));
                }
            }
        }
    }

    /// The stall detector, once a second. A running check is still when every thread that works for
    /// it (`lf_core::threadmem`: its check thread and the pool tasks it started) waits in a futex, the
    /// process outside this thread used less than `STALL_CPU_NS` per second since the last look (so
    /// whatever the check may wait for, on whichever thread, is not working either) and no header pass
    /// is in progress (the watchdog's import limit covers an import that does not end). Still for
    /// `stall_s`: stalled. No allocation unless a check is still, and then only to read what its
    /// threads wait in.
    fn police_stalls(&mut self, now: Instant) {
        let shared = self.shared.clone();
        let limit = shared.cfg.stall_s;
        if limit <= 0.0 || !threadmem::available() || self.leaving || self.stop_started.is_some() {
            return;
        }
        let (process, own) = (threadmem::process_cpu_ns(), threadmem::own_cpu_ns());
        // the first look has nothing to compare with: progress, as far as it knows
        let busy = match self.stall.last.replace((now, process, own)) {
            None => true,
            Some((at, p, o)) => {
                let used = process.saturating_sub(p).saturating_sub(own.saturating_sub(o));
                let allowed = STALL_CPU_NS as f64 * now.duration_since(at).as_secs_f64().max(0.001);
                used as f64 >= allowed
            }
        };
        let header = catch_unwind(AssertUnwindSafe(|| shared.engine.header_pass_age())).unwrap_or(None).is_some();
        if busy || header {
            for fl in self.flights.values_mut() {
                fl.still_since = None;
            }
            return;
        }
        let mut stalled = Vec::new();
        for (id, fl) in self.flights.iter_mut() {
            let Some((wid, _)) = fl.running else { continue };
            // A cancelled check has the kill ladder at work.
            if self.workers.get(&wid).and_then(|w| w.busy.as_ref()).is_none_or(|b| b.cancelled_at.is_some()) {
                fl.still_since = None;
                continue;
            }
            let (mut threads, mut waiting) = (0u32, 0u32);
            threadmem::each_thread(|_, tid, of| {
                if of == *id {
                    threads += 1;
                    waiting += (threadmem::thread_waiting(tid) == threadmem::Waiting::Futex) as u32;
                }
            });
            if threads == 0 || waiting < threads {
                fl.still_since = None;
                continue;
            }
            let since = *fl.still_since.get_or_insert(now);
            if now.duration_since(since) >= secs(limit) {
                stalled.push((*id, wid, threads));
            }
        }
        for (id, wid, threads) in stalled {
            self.stalled(id, wid, threads, now);
        }
    }

    /// Check `id` on worker `wid` is stalled: the stacks of every thread are written, its waiters are
    /// answered with an internal error (never stock), its bytes are quarantined for this release, its
    /// thread is given up and the server drains and leaves for a fresh process.
    fn stalled(&mut self, id: u64, wid: u64, threads: u32, now: Instant) {
        let shared = self.shared.clone();
        let Some(fl) = self.flights.remove(&id) else { return };
        self.by_key.remove(&fl.key);
        let file = fl.req.file_name.clone();
        let still = fl.still_since.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        let what = format!(
            "check {id} ({file}) stalled: its {threads} thread(s) have waited in a futex for {still:.0} s while the rest of the \
             process used no processor time"
        );
        let stamp = platform::rfc3339(platform::now_ms()).replace([':', '-'], "");
        let dir = shared.layout.root.join("stalls").join(format!("{}-check{id}", stamp.split('.').next().unwrap_or(&stamp)));
        let dump = crate::prof::stacks(&dir, &what);
        let stacks = match &dump {
            Ok(_) => format!("stacks in {}", dir.display()),
            Err(e) => format!("no stack dump: {e}"),
        };
        shared.log(format!("{what}; {stacks}"));
        self.stall.last_dir = dump.is_ok().then(|| dir.display().to_string());
        shared.counters.stalls.fetch_add(1, Relaxed);
        shared.counters.errors.fetch_add(1, Relaxed);
        fl.cancel.cancel();
        self.quarantine(id, &fl.req, Kind::Stall, stacks.clone());
        let started = fl.running.map_or(now, |(_, t)| t);
        let reason = format!(
            "internal error: the check stalled: its threads waited on each other and used no processor time for {still:.0} s \
             (check {id}; {stacks}); this file could not be checked"
        );
        let o = Outcome {
            kind: OutcomeKind::Error,
            exit_code: INTERNAL_ERROR,
            stdout: Arc::default(),
            stats_json: String::new(),
            path: AnswerPath::Error,
            reason,
            check_id: id,
            queue_ms: ms(started.duration_since(fl.submitted)),
            run_ms: ms(now.duration_since(started)),
            hold: fl.hold,
            mem: fl.mem,
            mem_thread: fl.thread,
            mem_peak_limit: peak_limit(&fl),
            events: fl.events | SERVER_KILLED,
            attach: dump.is_ok().then(|| dir.clone()),
        };
        self.answer(fl.waiters, Arc::new(o));
        // Nothing new starts, and the drain does not wait for its thread, which will not come back.
        self.begin_drain_for("stall", now, format!("check {id} ({file}) stalled"));
        if let Some(b) = self.workers.get_mut(&wid).and_then(|w| w.busy.as_mut()) {
            b.answered = Some((INTERNAL_ERROR, "stall"));
        }
        self.give_up_as(wid, now, "stalled", None);
    }

    /// Leaves for a fresh process, which the supervisor starts: the way out when memory does not come
    /// back. Every request that has no answer yet is answered "retry": its client waits for the next
    /// server and sends it again.
    fn restart(&mut self, cause: &str, why: String) {
        if self.stop_started.is_some() || self.leaving {
            return;
        }
        let shared = self.shared.clone();
        let status = crate::watchdog::EXIT_RESTART;
        // the running checks it cuts (their clients send them again): an exit that cuts none is an idle
        // restart, counted apart (`restart::record`, status `restarts.cut`)
        let cut: Vec<u64> = self.workers.values().filter(|w| !w.warm).filter_map(|w| w.busy.as_ref()).map(|b| b.id).collect();
        // requests that wait (queued, or requeued after a stop for memory) are not cut, but run again in
        // the next server: counted apart among the idle exits
        let waiting = self.flights.values().filter(|fl| fl.running.is_none() && !fl.warm).count();
        let kind = match (cut.len(), waiting) {
            (0, 0) => "an idle restart: it cuts no running check".to_string(),
            (0, w) => format!("an idle restart: it cuts no running check; {w} request(s) waiting run in the next server"),
            (c, _) => format!("it cuts {c} running check(s)"),
        };
        shared.log(format!("{why}; leaving with status {status} for a fresh process ({kind})"));
        if cut.is_empty() {
            shared.counters.idle_exits.fetch_add(1, Relaxed);
            if waiting > 0 {
                shared.counters.idle_exits_waiting.fetch_add(1, Relaxed);
            }
        } else {
            shared.counters.cutting_exits.fetch_add(1, Relaxed);
        }
        for id in &cut {
            if let Some(fl) = self.flights.get_mut(id) {
                fl.events |= EXIT_CUT;
            }
        }
        self.leaving = true;
        shared.restarting.store(true, SeqCst);
        restart::record(&shared.cfg.socket, cause, &why, Some(cut.len() as u64));
        if cause == "memory" {
            // what drove the exit: only those are struck by the next server (`crashlog::Entry::driver`)
            let drivers = self.memory_drivers();
            if !drivers.is_empty() {
                let names: Vec<String> = drivers.iter().map(|(id, why)| format!("check {id} ({why})")).collect();
                shared.log(format!("the memory exit was driven by {}; the other checks in flight run again at once in the next server", names.join(", ")));
                for (id, _) in &drivers {
                    self.crash.journal.update(*id, |e| e.driver = true);
                }
            }
            // requests waiting for another run after a stop for memory, or that came as memory
            // suspects and have not started: struck by the next server, so that the same request is
            // not run toward the same exit again and again. Where the allocator counts live bytes per
            // check, not one stopped while it held less than `VICTIM_MIN_BYTES`: it took no part in
            // the exit (rc9i: a native_decide file at 6 MB, stopped beside a 51 GB solo check and
            // struck at the idle exit that followed, sent to the solo lane and timed out).
            let exact = shared.live_bytes.is_some();
            for (id, fl) in self
                .flights
                .iter()
                .filter(|(_, fl)| fl.running.is_none() && !fl.warm && (fl.mem_stops > 0 || fl.staged))
                .filter(|(_, fl)| !exact || fl.staged || fl.peak >= VICTIM_MIN_BYTES)
            {
                self.crash.note_waiting(*id, &fl.req.contents, &fl.req.file_name, fl.peak);
            }
        }
        self.crash.journal.mark_left(&format!("restart ({cause}): {why}"), false);
        // Before the first client hears of it: one that finds no socket must find the sign.
        restart::mark(Some(&shared.cfg.socket), shared.cfg.spool.as_deref());
        let ids: Vec<u64> = self.flights.keys().copied().collect();
        for id in ids {
            self.cancel_flight(id, Why::Restart);
        }
        if let Some(hook) = &shared.on_restart {
            hook(status);
            self.begin_shutdown();
            return;
        }
        shared.stopping.store(true, SeqCst);
        self.close_listener();
        let reply = Arc::new(Reply::new());
        shared.writer.push(WriteOp::Stop(reply.clone()));
        reply.wait(Some(Duration::from_secs(2)));
        // Not `exit`: a check that ignores its cancellation may hold what an exit handler waits for.
        platform::exit_now(status);
    }

    /// Ends the accept thread and retires the socket, so that a connect is refused from here on, and
    /// gives the request threads that exist a moment to send their answers and queue their verdict
    /// lines.
    fn close_listener(&self) {
        let shared = &self.shared;
        shared.closed.store(true, SeqCst);
        // The accept thread sees the flag when a connection arrives.
        let _ = std::os::unix::net::UnixStream::connect(&shared.cfg.socket);
        let _ = std::fs::remove_file(&shared.cfg.socket);
        let deadline = Instant::now() + Duration::from_secs(2);
        while shared.conns.load(SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn next_wait(&self, now: Instant) -> Duration {
        let cfg = &self.shared.cfg;
        let mut wait = Duration::from_millis(100).min(self.next_mem_poll.saturating_duration_since(now));
        if cfg.capacity_file.is_some() {
            wait = wait.min(self.next_capacity_poll.saturating_duration_since(now));
        }
        let timeout = secs(cfg.timeout_s);
        let grace = secs(cfg.cancel_grace_s);
        for w in self.workers.values() {
            if let Some(b) = &w.busy {
                let deadline = match b.cancelled_at {
                    None => (b.started + timeout).checked_sub(b.ran_before).unwrap_or(now),
                    Some(t) => t + grace,
                };
                wait = wait.min(deadline.saturating_duration_since(now));
            }
        }
        wait.max(Duration::from_millis(1))
    }

    fn running_info(&self, now: Instant) -> Vec<InFlightInfo> {
        let mut v: Vec<InFlightInfo> = self
            .flights
            .iter()
            .filter_map(|(id, fl)| {
                let (_, started) = fl.running?;
                let mem_bytes = catch_unwind(AssertUnwindSafe(|| self.shared.engine.check_memory(*id))).unwrap_or(None);
                let mem_bytes = mem_bytes.map(|m| charge(self.shared.live_bytes.is_some(), m, fl.thread));
                Some(InFlightInfo {
                    id: *id,
                    file: fl.req.file_name.clone(),
                    running_ms: now.duration_since(started).as_millis() as u64,
                    age_ms: now.duration_since(fl.submitted).as_millis() as u64,
                    waiters: fl.waiters.len(),
                    mem_bytes,
                    thread_bytes: fl.thread,
                })
            })
            .collect();
        v.sort_by_key(|c| c.id);
        v
    }

    /// Cancels the running check `policy` picks; `cause` goes into the log line.
    fn shed(&mut self, policy: VictimPolicy, why: Why, cause: &str) -> Option<u64> {
        let running = self.running_info(Instant::now());
        let victim = policy(&running)?;
        let file = running.iter().find(|c| c.id == victim).map(|c| c.file.clone()).unwrap_or_default();
        if !self.cancel_flight(victim, why) {
            return None;
        }
        self.shared.counters.sheds.fetch_add(1, Relaxed);
        self.shared.log(format!("{cause}: cancelled check {victim} ({file})"));
        Some(victim)
    }

    fn status(&self) -> Json {
        let now = Instant::now();
        let cfg = &self.shared.cfg;
        let c = &self.shared.counters;
        let st = &self.shared.store_stats;
        let secs = |d: Duration| ms(d).round() / 1000.0;
        let mut checks = Vec::new();
        let mut ids: Vec<&u64> = self.flights.keys().collect();
        ids.sort();
        for id in ids {
            let fl = &self.flights[id];
            let mut j = Json::obj()
                .with("id", *id)
                .with("file", fl.req.file_name.as_str())
                .with("age_s", secs(now.duration_since(fl.submitted)))
                .with("state", match (fl.running, fl.held_for) {
                    (Some(_), _) => "running",
                    (None, Some(_)) => "held",
                    (None, None) => "queued",
                })
                .with("waiters", fl.waiters.len());
            if fl.attempt > 1 {
                j = j.with("attempt", u64::from(fl.attempt));
            }
            if fl.isolated {
                j = j.with("isolated", true);
            }
            if fl.lane != Lane::Shared {
                // "requeued: solo lane" and what it was stopped at
                j = j.with("lane", fl.lane.name()).with("peak_bytes", fl.peak).with("need_bytes", fl.need);
            }
            if fl.running.is_none() {
                j = j.with("waiting_for", HOLDS[fl.held_by]);
            }
            if let Some((_, started)) = fl.running {
                j = j.with("running_s", secs(now.duration_since(started)));
                if let Some(mem) = catch_unwind(AssertUnwindSafe(|| self.shared.engine.check_memory(*id))).unwrap_or(None) {
                    // charged (`charge`); the process's growth since it began apart
                    j = j.with("mem_bytes", charge(self.shared.live_bytes.is_some(), mem, fl.thread)).with("process_growth_bytes", mem);
                }
                if let Some(t) = fl.thread {
                    j = j
                        .with("mem_thread_bytes", t)
                        .with("touched_bytes", fl.touched)
                        .with("floor_bytes", fl.floor)
                        .with("own_peak_bytes", fl.thread_peak.max(t))
                        .with("stop_at_bytes", fl.stop_at);
                }
            }
            if let Some(v) = fl.held_for {
                j = j.with("retry_of", v);
            }
            checks.push(j);
        }
        // Cancelled checks whose engine call has not returned yet still hold a worker.
        for w in self.workers.values() {
            if let Some(b) = &w.busy {
                if let Some(t) = b.cancelled_at {
                    checks.push(
                        Json::obj()
                            .with("id", b.id)
                            .with("file", b.file.as_str())
                            .with("age_s", secs(now.duration_since(b.started)))
                            .with("state", "stopping")
                            .with("stopping_s", secs(now.duration_since(t))),
                    );
                }
            }
        }
        for l in self.lost.values() {
            checks.push(
                Json::obj()
                    .with("id", l.id)
                    .with("file", l.file.as_str())
                    .with("age_s", secs(now.duration_since(l.since)))
                    .with("state", "lost")
                    .with("engine_returned", l.returned.is_some())
                    .with("threads", check_threads(l.id).len())
                    .with("thread_bytes", l.thread),
            );
        }
        let n = |a: &AtomicU64| a.load(Relaxed);
        let engine = catch_unwind(AssertUnwindSafe(|| self.shared.engine.status_json())).ok().flatten();
        let engine = engine.and_then(|t| Json::parse(&t).ok());
        // The engine's background index sets (library search, `exact?`): a fresh server answers
        // correctly at once and is at full speed for such checks once none is queued or building.
        let indexes = engine.as_ref().and_then(|e| {
            // The embedded engine's own figures are under "own" in what its host reports.
            let e = e.get("own").unwrap_or(e);
            let queued = e.get("index_sets_queued")?.as_u64()?;
            let building = e.get("index_sets_building")?.as_u64()?;
            Some(Json::obj().with("queued", queued).with("building", building).with("ready", queued == 0 && building == 0))
        });
        let runtime_tasks = engine.as_ref().and_then(|e| e.get("runtime_tasks").or_else(|| e.get("own")?.get("runtime_tasks")).cloned());
        // One place for an operator: is this server warm, healthy, and what went wrong before it.
        let health = Json::obj()
            .with("release", Json::obj().with("version", lf_core::bugs::VERSION).with("commit", lf_core::bugs::COMMIT))
            .with("uptime_s", secs(self.shared.started.elapsed()))
            .with("indexes", indexes.clone())
            .with("runtime_tasks", runtime_tasks)
            .with(
                "stalls",
                Json::obj()
                    .with("count", n(&c.stalls))
                    .with("watching", cfg.stall_s > 0.0 && threadmem::available())
                    .with("last_dir", self.stall.last_dir.clone()),
            )
            .with(
                "crashes",
                Json::obj()
                    .with("quarantined", n(&c.crash_quarantined))
                    .with("answered", n(&c.crash_killed))
                    .with("suspects", self.crash.suspects.map.len()),
            )
            .with("restarts", self.shared.restarts.clone())
            .with("stop_refused", self.refusals_json(now))
            .with("bug_dir", cfg.bug_dir.as_ref().map(|d| d.display().to_string()));
        let idle_since = (self.idle_over_hard_since)
            .or(self.pressure.as_ref().and_then(|p| p.idle_since))
            .or(self.idle_over_restart_since);
        let idle_over_limit = idle_since.map(|t| now.duration_since(t));
        // Memory that stays above the limit with nothing running will not come back by itself.
        let stuck_over_limit = idle_over_limit.is_some_and(|d| d >= self::secs(cfg.cancel_grace_s));
        Json::obj()
            .with("pid", std::process::id() as u64)
            .with("uptime_s", secs(self.shared.started.elapsed()))
            .with("healthy", self.occupying_lost_workers() <= cfg.max_lost_workers && !stuck_over_limit)
            .with("stopping", self.stop_started.is_some())
            .with("concurrency", cfg.concurrency)
            .with("workers", self.workers.len())
            .with("running", self.workers.values().filter(|w| w.busy.is_some()).count())
            // cancelled checks whose work goes on: in their grace (a worker still busy with them) or given
            // up with threads that still run (`lost`, until those end or go inert)
            .with("stopping_checks", self.stopping_count())
            .with(
                "stopping",
                Json::obj().with("ended_later", self.stopping_ended).with("went_inert", self.stopping_inert),
            )
            .with("queued", self.queue.len())
            .with("admission", self.admission_hold().unwrap_or("open"))
            .with("lost_threads", self.lost_workers())
            .with("health", health)
            .with("indexes", indexes)
            .with("engine", engine)
            .with("checks", checks)
            .with(
                "cache",
                Json::obj()
                    .with("entries", n(&st.entries))
                    .with("bytes", n(&st.bytes))
                    .with("store_bytes", n(&st.bytes) + n(&st.tree_bytes))
                    .with("budget_bytes", n(&st.budget_bytes))
                    .with("hits", n(&st.hits))
                    .with("misses", n(&st.misses))
                    .with("writes", n(&st.writes))
                    .with("write_errors", n(&st.write_errors))
                    .with("writes_paused", n(&st.writes_paused) != 0)
                    .with("writes_skipped", n(&st.writes_skipped))
                    .with("evictions", n(&st.evictions))
                    .with("expired", n(&st.expired))
                    .with("corrupt", n(&st.corrupt))
                    .with("unconfirmed", self.recent.len()),
            )
            .with(
                // The engine's files under the store, as of the janitor's last complete walk.
                "janitor",
                Json::obj()
                    .with("files", n(&st.tree_files))
                    .with("bytes", n(&st.tree_bytes))
                    .with("expired", n(&st.tree_expired))
                    .with("evicted", n(&st.tree_evicted))
                    .with("tmp_removed", n(&st.tree_tmp_removed))
                    .with("errors", n(&st.tree_errors))
                    .with("walks", n(&st.walks))
                    .with("walking", n(&st.walking) != 0)
                    .with("last_walk_age_s", (n(&st.walks) > 0).then(|| platform::now_ms().saturating_sub(n(&st.last_walk_end_ms)) as f64 / 1000.0))
                    .with("last_walk_ms", n(&st.last_walk_took_ms))
                    .with("over_budget", n(&st.over_budget)),
            )
            .with(
                "memory",
                Json::obj()
                    .with("footprint_bytes", n(&self.shared.footprint_bytes))
                    .with("external_bytes", n(&self.shared.external_bytes))
                    .with("soft_bytes", cfg.memory_soft_bytes)
                    .with("hard_bytes", cfg.memory_hard_bytes)
                    .with("abort_bytes", cfg.memory_abort_bytes)
                    .with("idle_restart_bytes", cfg.memory_idle_restart_bytes)
                    .with("check_limit_bytes", self.check_limit())
                    .with("check_limit_cancels", n(&c.check_limit_cancels))
                    .with("early_kills", n(&c.early_kills))
                    .with("client_left_given_up", n(&c.client_left_given_up))
                    .with("over_limit_s", self.pressure.as_ref().map(|p| secs(now.duration_since(p.since))))
                    .with("victim", self.pressure.as_ref().and_then(|p| p.victim.as_ref()).map(|v| v.id))
                    .with("draining_s", self.drain.as_ref().map(|d| secs(now.duration_since(d.since))))
                    .with("idle_over_limit_s", idle_over_limit.map(secs))
                    .with("release_requests", n(&c.release_requests))
                    .with("sheds", n(&c.sheds))
                    .with("early_stops", n(&c.early_stops))
                    .with("stop_latency_s", (self.stop_latency() * 10.0).round() / 10.0)
                    .with("growth_stop_s", (self.growth_stop_s * 100.0).round() / 100.0)
                    .with("abort_margin_bytes", abort_margin_of(&self.shared))
                    .with("exits", Json::obj().with("cutting", n(&c.cutting_exits)).with("idle", n(&c.idle_exits)).with("idle_waiting", n(&c.idle_exits_waiting)))
                    .with("no_victim", n(&c.no_victim))
                    .with("held_memory_drains", n(&c.held_memory_drains))
                    .with("answer", match cfg.memory_answer {
                        MemoryAnswer::Retry => "retry",
                        MemoryAnswer::Killed => "killed",
                    })
                    .with("retries", n(&c.memory_retries))
                    .with("retries_held", self.flights.values().filter(|fl| fl.held_for.is_some()).count())
                    .with(
                        "lanes",
                        Json::obj()
                            .with("shared_limit_bytes", self.check_limit())
                            .with("solo_limit_bytes", self.solo_limit_now())
                            .with("solo_limit_configured_bytes", self.shared.cfg.solo_limit(self.idle_base))
                            .with("idle_base_bytes", self.idle_base)
                            .with("heavy", self.flights.values().filter(|fl| fl.lane == Lane::Heavy).count())
                            .with("solo", self.flights.values().filter(|fl| fl.lane == Lane::Solo).count())
                            .with("solo_running", self.solo_running)
                            .with("solo_wait_reason", self.solo_wait.map(|w| w.1))
                            .with("solo_wait_s", self.solo_wait.map(|w| (w.0.elapsed().as_secs_f64() * 10.0).round() / 10.0))
                            .with("stage", self.stage)
                            .with("memory_suspects", self.crash.suspects.memory.len()),
                    )
                    .with("killed", n(&c.memory_killed))
                    .with("rate_bytes_s", self.footprint_rate.bytes_s().round() as i64)
                    .with("given_up", self.lost.len())
                    .with("parked_threads", threadmem::parked_threads())
                    .with("parks_deferred_held", threadmem::parks_deferred_held())
                    .with("given_up_checks", self.marked_json())
                    .with("given_up_held_bytes", self.given_up_bytes)
                    // memory no running check's own figure and no given-up check accounts for: charged to none
                    .with("unattributed_bytes", self.unattributed_bytes())
                    .with("unattributed", self.unattributed_json())
                    // given-up checks tearing down, checks being stopped, and cut checks whose tag still
                    // holds memory on its way back (`ending`)
                    .with("tearing_down_bytes", self.tearing_bytes + self.stopping_bytes() + self.ending_bytes)
                    .with("stopping_bytes", self.stopping_bytes())
                    .with("ending_bytes", self.ending_bytes)
                    .with("tearing_down_checks", self.tearing_ids.len())
                    .with("held_for_given_up", self.pressure.as_ref().and_then(|p| p.held.as_ref().map(|h| h.0)))
                    .with("per_check_source", if self.shared.live_bytes.is_some() { "lr_alloc" } else { "touched_scaled" })
                    .with("huge_pages", huge_pages_status())
                    .with(
                        "allocator",
                        self.shared.give_back.is_some().then(|| {
                            Json::obj()
                                .with("stats", self.alloc_stats())
                                .with("trims", self.trims.runs)
                                .with("trimmed_bytes", self.trims.bytes)
                                .with("last_trim", self.trims.last_json.clone())
                        }),
                    )
                    .with("touched_scale", (self.touched_scale * 1000.0).round() / 1000.0)
                    .with("last_decision", self.last_decision.clone()),
            )
            .with(
                "capacity",
                Json::obj()
                    .with("file", cfg.capacity_file.as_ref().map(|p| p.to_string_lossy().into_owned()))
                    .with("level", self.capacity_text.as_str())
                    .with("disk_level", self.disk_text.as_str())
                    .with("read_errors", self.capacity_read_errors)
                    .with("kills", n(&c.capacity_kills)),
            )
            .with("warm", self.shared.warm.to_json())
            .with(
                "quarantine",
                Json::obj()
                    .with("hours", cfg.quarantine_hours)
                    .with("added", n(&c.quarantined))
                    .with("hits", n(&c.quarantine_hits))
                    .with("files", self.quarantine.to_json(platform::now_ms(), true).get("files").cloned()),
            )
            .with(
                "crash",
                self.crash.to_json().with("quarantined", n(&c.crash_quarantined)).with("killed", n(&c.crash_killed)),
            )
            .with(
                "stall",
                Json::obj()
                    .with("stall_s", cfg.stall_s)
                    .with("watching", cfg.stall_s > 0.0 && threadmem::available())
                    .with("stalls", n(&c.stalls))
                    .with("still", self.flights.values().filter(|fl| fl.still_since.is_some()).count())
                    .with("last_dir", self.stall.last_dir.clone()),
            )
            // Why the servers before this one left, as they noted it.
            .with("restarts", self.shared.restarts.clone())
            .with("release", Json::obj().with("version", lf_core::bugs::VERSION).with("commit", lf_core::bugs::COMMIT))
            .with("answers", answers(&|i| n(&c.answers[i])))
            .with("declines", declines(&self.declines, &HashMap::new()))
            .with("hold_ms", totals(&HOLDS, &|i| self.hold_ns[i]))
            .with("pre_ms", totals(&PRE, &|i| n(&c.pre_ns[i])))
            .with(
                "since_reset",
                Json::obj()
                    .with("age_s", secs(now.duration_since(self.mark.at)))
                    .with("requests", n(&c.requests).saturating_sub(self.mark.requests))
                    .with("uncacheable", n(&c.uncacheable).saturating_sub(self.mark.uncacheable))
                    .with("answers", answers(&|i| n(&c.answers[i]).saturating_sub(self.mark.answers[i])))
                    .with("declines", declines(&self.declines, &self.mark.declines))
                    .with("hold_ms", totals(&HOLDS, &|i| self.hold_ns[i].saturating_sub(self.mark.hold_ns[i])))
                    .with("pre_ms", totals(&PRE, &|i| n(&c.pre_ns[i]).saturating_sub(self.mark.pre_ns[i]))),
            )
            .with(
                "counters",
                Json::obj()
                    .with("requests", n(&c.requests))
                    .with("engine_runs", n(&c.engine_runs))
                    .with("joined", n(&c.joined))
                    .with("memory_retries", n(&c.memory_retries))
                    .with("isolated_reruns", n(&c.isolated_reruns))
                    .with("errors", n(&c.errors))
                    .with("killed", n(&c.killed))
                    .with("memory_killed", n(&c.memory_killed))
                    .with("timeouts", n(&c.timeouts))
                    .with("cancelled", n(&c.cancelled))
                    .with("panics", n(&c.panics))
                    .with("thread_deaths", n(&c.thread_deaths))
                    .with("lost_threads", n(&c.lost_threads))
                    .with("orphan_marks", n(&c.orphan_marks))
                    .with("header_spared", n(&c.header_spared))
                    .with("clients_gone", n(&c.clients_gone))
                    .with("uncacheable", n(&c.uncacheable))
                    .with("deps_changed", n(&c.deps_changed))
                    .with("path_in_output", n(&c.path_in_output))
                    .with("audit_marked", n(&c.audit_marked)),
            )
    }

    fn begin_shutdown(&mut self) {
        if self.stop_started.is_some() {
            return;
        }
        self.stop_started = Some(Instant::now());
        self.shared.stopping.store(true, SeqCst);
        let ids: Vec<u64> = self.flights.keys().copied().collect();
        for id in ids {
            self.cancel_flight(id, Why::Shutdown);
        }
        for wid in self.idle.drain(..) {
            if let Some(w) = self.workers.get(&wid) {
                w.inbox.push(Job::Exit);
            }
        }
    }

    fn finish(&mut self) {
        self.crash.journal.mark_left("stop", false);
        let shared = &self.shared;
        self.close_listener();
        shared.log("stopped".to_string());
        let reply = Arc::new(Reply::new());
        shared.writer.push(WriteOp::Stop(reply.clone()));
        reply.wait(Some(Duration::from_secs(30)));
        shared.stopped.store(true, SeqCst);
    }
}

/// Only completed runs with a verdict are replayed: signals and resource failures are not verdicts.
fn cacheable(exit_code: i32) -> bool {
    exit_code == 0 || exit_code == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A figure that churns does not grow; one that grows does, churning or not; a short history, or a
    /// jump at the start, is no sustained growth.
    #[test]
    fn sustained_growth_is_the_growth_of_the_least_held() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mb = |v: f64| v / (1u64 << 20) as f64;
        let (mut churn, mut grow, mut both) = (Rate::default(), Rate::default(), Rate::default());
        for i in 0..100u64 {
            let up = (i / 3) % 2 == 1;
            churn.note(at(i * 20), if up { 800 << 20 } else { 200 << 20 });
            grow.note(at(i * 20), (i * 20) << 20); // 1000 MB/s
            both.note(at(i * 20), ((i * 20) << 20) + if up { 600 << 20 } else { 0 });
        }
        assert!(mb(churn.sustained_bytes_s()).abs() < 1.0, "{}", mb(churn.sustained_bytes_s()));
        assert!((mb(grow.sustained_bytes_s()) - 1000.0).abs() < 30.0, "{}", mb(grow.sustained_bytes_s()));
        assert!((mb(both.sustained_bytes_s()) - 1000.0).abs() < 60.0, "{}", mb(both.sustained_bytes_s()));
        // 300 MB in 0.3 s: no sustained rate yet
        let mut burst = Rate::default();
        for i in 0..16u64 {
            burst.note(at(i * 20), (i * 20) << 20);
        }
        assert_eq!(burst.sustained_bytes_s(), 0.0);
        // 1.8 GB at its start, then still: no growth once a window has passed
        let mut start = Rate::default();
        for i in 0..100u64 {
            start.note(at(i * 20), if i == 0 { 0 } else { 1800 << 20 });
        }
        assert_eq!(start.sustained_bytes_s(), 0.0);
    }

    #[test]
    fn a_thread_in_the_allocators_free_loop_is_releasing() {
        assert!(releasing_memory("4711 R at lr_free::rloop::free_loop+0x3c"));
        assert!(releasing_memory("4711 S at lr_free::flush"));
        assert!(!releasing_memory("4711 R at lean_apply_1"));
        assert!(!releasing_memory("4711 ?"));
    }

    #[test]
    fn the_allocator_line_has_the_walk_only_from_a_runtime_that_fills_it() {
        let s = lf_core::allocstat::Stats { committed: 3 << 20, live: 2 << 20, ticker_state: 1, ticker_runs: 9, ..Default::default() };
        let old = alloc_text(&crate::server::alloc_stats_json(&s, false));
        assert!(old.starts_with("allocator committed 3 MB, resident at most 0 MB"), "{old}");
        assert!(!old.contains("live 2 MB") && !old.contains("glibc"), "{old}");
        let all = crate::server::alloc_stats_json(&s, true);
        assert_eq!(all.get("live_bytes").and_then(Json::as_u64), Some(2 << 20));
        assert_eq!(all.get("ticker_state").and_then(Json::as_str), Some("asleep"));
        let new = alloc_text(&all);
        assert!(new.contains("; live 2 MB,") && new.ends_with("purge thread asleep after 9 rounds"), "{new}");
    }

    #[test]
    fn decline_reasons_that_differ_in_numbers_count_together() {
        let a = reason_class("initializers of 39 modules that this header does not import have run in this process");
        let b = reason_class("initializers of 2 modules that this header does not import have run in this process");
        assert_eq!(a, b);
        assert_eq!(a, "initializers of N modules that this header does not import have run in this process");
        assert_eq!(reason_class("LEAN_SYSROOT is /a/lean-4.33.1/x86_64"), "LEAN_SYSROOT is /a/lean-N.N.N/xN_N");
        assert_eq!(reason_class("two\nlines"), "two lines");
        let long = reason_class(&"x".repeat(1000));
        assert!(long.len() < 210 && long.ends_with("..."), "{long}");

        let now: HashMap<String, u64> = [("a".to_string(), 5), ("b".to_string(), 7), ("c".to_string(), 1)].into();
        let before: HashMap<String, u64> = [("a".to_string(), 5), ("b".to_string(), 3)].into();
        assert_eq!(declines(&now, &HashMap::new()).to_string(), "{\"b\":7,\"a\":5,\"c\":1}");
        assert_eq!(declines(&now, &before).to_string(), "{\"b\":4,\"c\":1}");
    }
}
