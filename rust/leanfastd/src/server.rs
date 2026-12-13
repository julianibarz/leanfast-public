//! The server: threads, shared state and request handling.
//!
//! Threads and what each one owns:
//! - scheduler (`sched.rs`): in-flight table, FIFO queue, check workers, timeouts, memory policing;
//! - writer (this file): every write to the store (cache entries, index, eviction, verdict log, audit
//!   records) and the diagnostic log;
//! - check workers: one engine call at a time each;
//! - accept and spool: turn incoming requests into one short-lived request thread each;
//! - request threads: parse, look up the cache, wait for the scheduler's answer, reply.
//!
//! Threads talk only through `lf_core::sync` (lock-free queues, one-shot slots) and atomics.

use crate::sched::{self, Answer, Event, Holds, OutcomeKind, Slot, VictimPolicy, EVENTS, HOLDS};
use crate::{quarantine, warm};
use lf_core::cache::{self, CacheEntry, Lookup, StoreLayout, StoreStats, StoreWriter};
use lf_core::config::Config;
use lf_core::identity::{Deps, Identity, Key};
use lf_core::janitor::{Janitor, JanitorConfig};
use lf_core::json::Json;
use lf_core::platform;
use lf_core::proto::{self, CheckMsg, Request, Response};
use lf_core::restart;
use lf_core::sync::{Inbox, Reply};
use lf_core::verdict::{self, AnswerPath, AuditRecord, Verdict, VerdictLog};
use lf_core::{CheckRequest, Engine};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub type FootprintFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;
/// Per running check id, the fresh memory its threads have touched; `None` when the host does not
/// count that for every thread (`lf_core::threadmem::pool_covered`).
pub type ThreadMemFn = Arc<dyn Fn() -> Option<Vec<(u64, u64)>> + Send + Sync>;
pub type RestartFn = Arc<dyn Fn(i32) + Send + Sync>;

/// The allocator's exact live bytes per check tag (the check's id), and the call that drops a tag's
/// count once nothing works for that check any more (`lf_core::allocstat`).
#[derive(Clone)]
pub struct LiveBytes {
    pub read: Arc<dyn Fn(u64) -> u64 + Send + Sync>,
    pub release: Arc<dyn Fn(u64) + Send + Sync>,
}

impl LiveBytes {
    /// lr-alloc's `lr_alloc_live_bytes` / `lr_alloc_tag_release`, if the process has them; a release
    /// waits while the engine holds the tag for its reclaim (`lf_core::allocstat::release`).
    pub fn from_runtime() -> Option<LiveBytes> {
        let p = lf_core::allocstat::provider()?;
        Some(LiveBytes { read: Arc::new(move |tag| (p.live_bytes)(tag)), release: Arc::new(lf_core::allocstat::release) })
    }
}

/// The allocator's give-back on request (`lf_core::allocstat::GiveBack`): `trim` gives every free
/// page back to the system now and returns the bytes it gave back; `stats` is a snapshot of the
/// allocator's figures, as a JSON object, for the log and `status`.
#[derive(Clone)]
pub struct GiveBack {
    pub trim: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub stats: Arc<dyn Fn() -> Option<Json> + Send + Sync>,
}

impl GiveBack {
    /// lr-alloc's `lr_alloc_trim(0)` / `lr_alloc_stats`, if the process has them.
    pub fn from_runtime() -> Option<GiveBack> {
        let g = lf_core::allocstat::give_back()?;
        Some(GiveBack { trim: Arc::new(move || g.trim(0)), stats: Arc::new(move || g.stats().map(|(s, all)| alloc_stats_json(&s, all))) })
    }
}

/// lr-alloc's figures for the log and `status`; `all`: the runtime filled the page walk's and glibc's
/// figures too (runtime 89cba33 on), which are left out otherwise.
pub fn alloc_stats_json(s: &lf_core::allocstat::Stats, all: bool) -> Json {
    let base = Json::obj()
        .with("committed_bytes", s.committed)
        .with("resident_bytes", s.resident)
        .with("free_bytes", s.free_global + s.free_heaps)
        .with("cached_large_bytes", s.large_cache)
        .with("large_live_bytes", s.large_live)
        .with("purged_bytes", s.purged)
        .with("released_total_bytes", s.released_total)
        .with("purge_runs", s.purge_runs)
        .with("purge_syscalls", s.purge_syscalls);
    if !all {
        return base;
    }
    base.with("live_bytes", s.live)
        .with("free_in_use_bytes", s.free_in_use)
        .with("remote_wait_bytes", s.remote_wait)
        .with("pages_current_bytes", s.pages_current)
        .with("pages_partial_bytes", s.pages_partial)
        .with("pages_full_bytes", s.pages_full)
        .with("pages_abandoned_bytes", s.pages_abandoned)
        .with("abandoned_live_bytes", s.abandoned_live)
        .with("uncarved_bytes", s.uncarved)
        .with("young_bytes", s.young)
        .with("pinned_bytes", s.pinned)
        .with("split_pages", s.split_pages)
        .with("glibc_os_bytes", s.glibc_os)
        .with("glibc_used_bytes", s.glibc_used)
        .with("glibc_free_bytes", s.glibc_free)
        .with("ticker_runs", s.ticker_runs)
        .with("ticker_state", match s.ticker_state {
            0 => "not started",
            1 => "asleep",
            2 => "awake",
            3 => "off",
            _ => "unknown",
        })
}

/// The parts of a server that a host program may replace.
pub struct ServerOptions {
    /// Chooses the check the `shed` command cancels.
    pub shed_victim: VictimPolicy,
    /// Chooses the check that is cancelled for memory above the hard limit.
    pub memory_victim: VictimPolicy,
    /// Reads the process's memory footprint in bytes.
    pub footprint: FootprintFn,
    /// Reads what the threads of each check have touched (default: `lf_core::threadmem`).
    pub thread_memory: ThreadMemFn,
    /// Exact live bytes per check from the allocator (default: lr-alloc's, if linked in). When set,
    /// they are each check's figure; otherwise touched pages scaled by real growth are.
    pub live_bytes: Option<LiveBytes>,
    /// Free memory back to the system on request (default: lr-alloc's, if linked in): on memory
    /// pressure before admission is held, before the server leaves for memory, and when it goes idle.
    pub give_back: Option<GiveBack>,
    /// What the server does when only a fresh process helps (memory that does not come back). `None`:
    /// it writes out what is queued and ends the process with the given status (75). `Some`: the
    /// function is called and the server stops in the ordinary way. Either way the clients that wait
    /// are told to send their requests again.
    pub on_restart: Option<RestartFn>,
    /// The largest answer frame (`proto::MAX_FRAME`): parts of a verdict's output are at most half of
    /// it (and `proto::CHUNK`), and a client that does not read parts gets an internal error for an
    /// output whose frame would be larger. Lowered only by tests (`LEANFAST_TEST_MAX_FRAME` in the
    /// default), to try outputs above it without gigabytes.
    pub frame_limit: usize,
    /// The machine's memory, from which the memory limits are derived at the start
    /// (`Config::clamp_to_machine`), with the abort margin and the crash suspects' least share
    /// (`crashlog::attribute_on`). 0: unknown, the limits stay as set (the tests' default).
    pub machine_memory: u64,
}

/// `lf_core::threadmem` as the scheduler reads it, once per memory poll.
pub fn thread_memory() -> Option<Vec<(u64, u64)>> {
    use lf_core::threadmem;
    threadmem::pool_covered().then(|| threadmem::Sampler::new().sample().into_iter().map(|g| (g.id, g.bytes)).collect())
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions {
            shed_victim: sched::newest_check,
            memory_victim: sched::largest_or_longest,
            footprint: Arc::new(platform::footprint_bytes),
            thread_memory: Arc::new(thread_memory),
            live_bytes: LiveBytes::from_runtime(),
            give_back: GiveBack::from_runtime(),
            on_restart: None,
            frame_limit: std::env::var("LEANFAST_TEST_MAX_FRAME")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n >= 64)
                .map_or(proto::MAX_FRAME, |n| n.min(proto::MAX_FRAME)),
            machine_memory: platform::physical_memory_bytes(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Counters {
    pub requests: AtomicU64,
    pub engine_runs: AtomicU64,
    pub joined: AtomicU64,
    pub timeouts: AtomicU64,
    pub cancelled: AtomicU64,
    pub sheds: AtomicU64,
    /// Stops before the hard limit on a projection: none since zeroown (no such stop is made); kept at
    /// 0 in status for the soak tooling.
    pub early_stops: AtomicU64,
    /// Exits for memory: those that cut running checks (memory-driven restarts) and idle ones that cut
    /// none.
    pub cutting_exits: AtomicU64,
    pub idle_exits: AtomicU64,
    /// Of `idle_exits`, those with requests waiting (queued, or requeued after a stop for memory): they
    /// run again in the next server.
    pub idle_exits_waiting: AtomicU64,
    /// Decisions to stop a check for memory that found none holding a known share (`Sched::no_victim`):
    /// nothing was cut.
    pub no_victim: AtomicU64,
    /// Drains because admission was held for memory given-up checks hold (`memory_held_restart_s`).
    pub held_memory_drains: AtomicU64,
    /// Checks cancelled for holding more than `memory_check_gb` themselves.
    pub check_limit_cancels: AtomicU64,
    /// Memory victims sent to `Engine::kill` before the grace period was over, because they kept growing.
    pub early_kills: AtomicU64,
    /// Threads given up on for checks whose clients had all left: not a defect, no bundle.
    pub client_left_given_up: AtomicU64,
    /// Checks stopped for memory that run again in the server, and requests the server answered
    /// "killed" for memory (quarantine hits among them).
    pub memory_retries: AtomicU64,
    pub memory_killed: AtomicU64,
    /// Checks run once more, isolated, after the engine declined or panicked; requests answered with
    /// an internal error (exit 70, path "error"); requests answered "killed" on the server's own
    /// authority (time, memory, capacity, quarantine), the memory ones included.
    pub isolated_reruns: AtomicU64,
    pub errors: AtomicU64,
    pub killed: AtomicU64,
    /// Files taken into the quarantine, and requests answered "killed" because of it.
    pub quarantined: AtomicU64,
    pub quarantine_hits: AtomicU64,
    /// Files quarantined for having crashed a server, and requests answered "killed: crashed the
    /// server" because of it.
    pub crash_quarantined: AtomicU64,
    pub crash_killed: AtomicU64,
    /// Checks found stalled (`stall_s`) and answered with an internal error.
    pub stalls: AtomicU64,
    pub panics: AtomicU64,
    pub thread_deaths: AtomicU64,
    pub lost_threads: AtomicU64,
    /// Cancelled checks that returned while threads of Lean's pool still worked for them: marked for parking.
    pub orphan_marks: AtomicU64,
    /// Cancelled checks past their grace in their header pass, left to finish it (not given up).
    pub header_spared: AtomicU64,
    pub clients_gone: AtomicU64,
    pub audit_marked: AtomicU64,
    pub capacity_kills: AtomicU64,
    pub uncacheable: AtomicU64,
    /// Results not stored because the dependencies changed while the check ran, and because the
    /// output names the search path.
    pub deps_changed: AtomicU64,
    pub path_in_output: AtomicU64,
    pub release_requests: AtomicU64,
    /// Requests by how they were answered, indexed by `AnswerPath::index`; counted just before the
    /// answer is sent, so a client that has its answer is in these numbers.
    pub answers: [AtomicU64; AnswerPath::ALL.len()],
    /// Time from arrival to the queue, by part of `PRE`, summed over requests, in nanoseconds.
    pub pre_ns: [AtomicU64; PRE.len()],
}

/// The parts of the time from a request's arrival until it is queued: reading and decoding it,
/// checking its arguments and environment, the dependency fingerprint, the cache key, the result
/// cache, the scheduler's look for an unconfirmed result or a running twin, the quarantine, the rest
/// of the way to the scheduler's queue, and whatever else the request thread did.
pub(crate) const PRE: [&str; 9] = ["read", "admit", "deps", "key", "cache", "unconfirmed", "quarantine", "sched", "other"];
const READ: usize = 0;
const ADMIT: usize = 1;
const DEPS: usize = 2;
const KEY: usize = 3;
const CACHE: usize = 4;
const UNCONFIRMED: usize = 5;
const QUARANTINE: usize = 6;
const SCHED: usize = 7;
const OTHER: usize = 8;

/// The parts of `PRE` a request got to.
#[derive(Clone, Copy, Default)]
struct Pre([Option<Duration>; PRE.len()]);

impl Pre {
    fn set(&mut self, part: usize, d: Duration) {
        self.0[part] = Some(d);
    }

    /// `OTHER`: the time from `start` to `end` that no part of the request thread's accounts for.
    fn rest(&mut self, start: Instant, end: Instant) {
        let named: Duration = self.0[ADMIT..=CACHE].iter().flatten().sum();
        self.set(OTHER, end.saturating_duration_since(start).saturating_sub(named));
    }

    /// The scheduler's parts, once it has taken the request in.
    fn add_scheduler_parts(&mut self, slot: &Slot) {
        let ns = |i: usize| Duration::from_nanos(slot.pre_ns[i].load(Relaxed));
        if ns(0).is_zero() {
            return;
        }
        self.set(UNCONFIRMED, ns(1));
        self.set(QUARANTINE, ns(2));
        self.set(SCHED, ns(0).saturating_sub(ns(1) + ns(2)));
    }
}

pub(crate) enum WriteOp {
    Put { key: Key, entry: CacheEntry },
    Touch(Key),
    Remove(Key),
    Verdict { time_ms: u64, line: String },
    Audit(Box<AuditRecord>),
    Log(String),
    /// The machine's disk level left "ok" (`true`) or returned to it.
    DiskWarning(bool),
    /// The engine answered a check with this header: one more use in the warm-up table.
    WarmUse(Box<warm::Entry>),
    /// The quarantine table changed: its file's new content.
    Quarantine(String),
    /// Filled once everything queued before it has been written.
    Sync(Arc<Reply<()>>),
    Stop(Arc<Reply<()>>),
}

pub(crate) struct Shared {
    pub cfg: Config,
    /// `ServerOptions::machine_memory`.
    pub machine_memory: u64,
    pub engine: Arc<dyn Engine>,
    pub layout: StoreLayout,
    pub sched: Inbox<Event>,
    pub writer: Inbox<WriteOp>,
    pub store_stats: Arc<StoreStats>,
    pub counters: Counters,
    pub stopping: AtomicBool,
    pub stopped: AtomicBool,
    /// The server leaves for a fresh process: requests are answered "retry".
    pub restarting: AtomicBool,
    /// The listening socket is to be closed.
    pub closed: AtomicBool,
    /// Request threads that have not finished.
    pub conns: AtomicU64,
    /// Wall clock of the scheduler's last loop turn; request threads use it as the liveness signal.
    pub sched_beat_ms: AtomicU64,
    /// The server's own footprint plus the engine's child processes, as last sampled.
    pub footprint_bytes: AtomicU64,
    pub external_bytes: AtomicU64,
    /// Requests whose answer is being sent but whose verdict line is not queued yet.
    pub answering: AtomicU64,
    /// Requests handed to the scheduler whose answer has not been sent yet.
    pub waiting: AtomicU64,
    pub footprint: FootprintFn,
    pub thread_memory: ThreadMemFn,
    pub live_bytes: Option<LiveBytes>,
    pub give_back: Option<GiveBack>,
    pub on_restart: Option<RestartFn>,
    pub shed_victim: VictimPolicy,
    pub memory_victim: VictimPolicy,
    /// `ServerOptions::frame_limit`.
    pub frame_limit: usize,
    /// Differs between two servers; names this one in "retry" answers.
    pub salt: u64,
    /// `restart::history` as this server found it.
    pub restarts: Json,
    pub warm: warm::Stats,
    pub started: Instant,
    /// What the spool's `alive` file says (`spool::prepare`).
    pub spool_alive: String,
    pub bundles: crate::bundles::Bundles,
}

impl Shared {
    pub fn log(&self, msg: String) {
        self.writer.push(WriteOp::Log(msg));
    }

    fn count(&self, path: AnswerPath) {
        self.counters.answers[path.index()].fetch_add(1, Relaxed);
    }

    pub fn scheduler_alive(&self) -> bool {
        platform::now_ms().saturating_sub(self.sched_beat_ms.load(Relaxed)) < 5000
    }
}

/// A running server. Dropping it does not stop it; call [`Server::shutdown`].
pub struct Server {
    shared: Arc<Shared>,
    scheduler: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(cfg: Config, engine: Arc<dyn Engine>) -> io::Result<Server> {
        Server::start_with(cfg, engine, ServerOptions::default())
    }

    pub fn start_with(mut cfg: Config, engine: Arc<dyn Engine>, opts: ServerOptions) -> io::Result<Server> {
        let clamped = cfg.clamp_to_machine(opts.machine_memory);
        let layout = StoreLayout::new(&cfg.store);
        fs::create_dir_all(layout.objects())?;
        fs::create_dir_all(layout.tmp())?;
        fs::create_dir_all(layout.audit().join("pending"))?;
        let log = VerdictLog::open(layout.verdicts())?;

        // A socket file left by a dead server would make bind fail; a live server answers a connect.
        if cfg.socket.exists() {
            if UnixStream::connect(&cfg.socket).is_ok() {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, "another server is listening on the socket"));
            }
            fs::remove_file(&cfg.socket)?;
        }
        // Only the owner may reach the socket and the spool: a reply is trusted by the client.
        let mut warnings = clamped;
        if let Some(dir) = cfg.socket.parent().filter(|d| !d.as_os_str().is_empty()) {
            warnings.extend(private_dir(dir)?);
        }
        let listener = UnixListener::bind(&cfg.socket)?;
        fs::set_permissions(&cfg.socket, fs::Permissions::from_mode(cfg.socket_mode))?;
        let mut spool_alive = String::new();
        if let Some(spool) = &cfg.spool {
            warnings.extend(private_dir(spool)?);
            spool_alive = crate::spool::prepare(spool)?;
        }
        // no sign that a server left for this one: a clean start, whose restart counts are its own
        if restart::marked_ms(Some(&cfg.socket), cfg.spool.as_deref()).is_none() {
            restart::new_period(&cfg.socket);
        }
        restart::clear(Some(&cfg.socket), cfg.spool.as_deref());

        let now = platform::now_ms();
        let shared = Arc::new(Shared {
            layout,
            engine,
            sched: Inbox::new(),
            writer: Inbox::new(),
            store_stats: Arc::new(StoreStats::default()),
            counters: Counters::default(),
            stopping: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            conns: AtomicU64::new(0),
            sched_beat_ms: AtomicU64::new(now),
            footprint_bytes: AtomicU64::new(0),
            external_bytes: AtomicU64::new(0),
            answering: AtomicU64::new(0),
            waiting: AtomicU64::new(0),
            footprint: opts.footprint,
            thread_memory: opts.thread_memory,
            live_bytes: opts.live_bytes,
            give_back: opts.give_back,
            on_restart: opts.on_restart,
            shed_victim: opts.shed_victim,
            memory_victim: opts.memory_victim,
            frame_limit: opts.frame_limit,
            machine_memory: opts.machine_memory,
            salt: now ^ ((std::process::id() as u64) << 32),
            restarts: restart::history(&cfg.socket),
            warm: warm::Stats::default(),
            started: Instant::now(),
            spool_alive,
            bundles: crate::bundles::Bundles::new(&cfg),
            cfg,
        });

        let warm_table = warm::Table::load(&warm::file(&shared.layout));
        let to_warm = warm_table.most_used(shared.cfg.warm_headers);
        let s = shared.clone();
        thread::Builder::new().name("lf-writer".into()).spawn(move || writer_main(s, log, warm_table))?;
        let s = shared.clone();
        let scheduler = thread::Builder::new().name("lf-sched".into()).spawn(move || sched::run(s))?;
        let s = shared.clone();
        thread::Builder::new().name("lf-accept".into()).spawn(move || accept_main(s, listener))?;
        if shared.cfg.spool.is_some() {
            let s = shared.clone();
            thread::Builder::new().name("lf-spool".into()).spawn(move || crate::spool::spool_main(s))?;
        }
        for w in warnings {
            shared.log(w);
        }
        shared.log(format!(
            "serving on {} (concurrency {}, store {})",
            shared.cfg.socket.display(),
            shared.cfg.concurrency,
            shared.cfg.store.display()
        ));
        if !to_warm.is_empty() {
            shared.warm.headers.store(to_warm.len() as u64, SeqCst);
            let s = shared.clone();
            thread::Builder::new().name("lf-warm".into()).spawn(move || warm::warm_main(s, to_warm))?;
        }
        Ok(Server { shared, scheduler: Some(scheduler) })
    }

    /// Asks the server to stop: running checks are cancelled, their clients are told to send again (Retry).
    pub fn shutdown(&self) {
        self.shared.sched.push(Event::Shutdown { reply: None });
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.stopped.load(SeqCst)
    }

    /// Waits until the server has stopped (after `shutdown` or a `shutdown` request on the socket).
    pub fn join(mut self) {
        if let Some(h) = self.scheduler.take() {
            let _ = h.join();
        }
    }

    /// The same JSON the `status` request returns.
    pub fn status(&self) -> String {
        let reply = Arc::new(Reply::new());
        self.shared.sched.push(Event::Status { reply: reply.clone(), reset: false });
        reply.wait(Some(Duration::from_secs(5))).cloned().unwrap_or_else(|| "{\"healthy\":false}".to_string())
    }

    /// Waits until the cache entry, verdict line and audit record of every request answered so far are
    /// on disk.
    pub fn flush(&self) {
        // A request thread answers its client first and queues the verdict line right after.
        let give_up = Instant::now() + Duration::from_secs(30);
        while self.shared.answering.load(SeqCst) != 0 && Instant::now() < give_up {
            thread::sleep(Duration::from_micros(200));
        }
        let reply = Arc::new(Reply::new());
        self.shared.writer.push(WriteOp::Sync(reply.clone()));
        reply.wait(Some(Duration::from_secs(30)));
    }
}

/// Creates `dir` for its owner only if it is missing. An existing directory is left as it is; the
/// result is a warning if other users can get into it.
fn private_dir(dir: &std::path::Path) -> io::Result<Option<String>> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        return Ok(None);
    }
    let mode = fs::metadata(dir)?.permissions().mode() & 0o777;
    Ok((mode & 0o077 != 0).then(|| format!("warning: {} is open to other users (mode {mode:o})", dir.display())))
}

fn log_line(msg: &str) {
    platform::write_stderr(&format!("{} leanfastd: {msg}\n", platform::rfc3339(platform::now_ms())));
}

/// A failure that repeats with every write (a full disk) is logged once a minute, with a count.
#[derive(Default)]
struct Repeated {
    last_ms: Option<u64>,
    since: u64,
}

impl Repeated {
    /// The line to log for this failure, if one is due.
    fn failed(&mut self, what: &str, e: &dyn std::fmt::Display, now_ms: u64) -> Option<String> {
        if self.last_ms.is_some_and(|t| now_ms.saturating_sub(t) < 60_000) {
            self.since += 1;
            return None;
        }
        let more = std::mem::take(&mut self.since);
        self.last_ms = Some(now_ms);
        Some(if more > 0 { format!("{what} failed: {e} ({more} more since the last line)") } else { format!("{what} failed: {e}") })
    }

    /// The line to log when writes work again after failures that were not logged.
    fn worked(&mut self, what: &str) -> Option<String> {
        self.last_ms.take()?;
        let more = std::mem::take(&mut self.since);
        Some(format!("{what} works again ({more} more failures since the last line)"))
    }
}

fn writer_main(shared: Arc<Shared>, mut log: VerdictLog, mut warm_table: warm::Table) {
    let cfg = &shared.cfg;
    let warm_file = warm::file(&shared.layout);
    let mut warm_written = Instant::now();
    let save_warm = |table: &mut warm::Table| {
        if let Err(e) = table.save(&warm_file, &shared.layout.tmp()) {
            log_line(&format!("cannot write {}: {e}", warm_file.display()));
        }
    };
    let mut store = match StoreWriter::open(shared.layout.clone(), cfg.store_fsync, shared.store_stats.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            log_line(&format!("result cache disabled: {e}"));
            None
        }
    };
    // One budget and one age limit for the result cache and the engine's files; see `lf_core::janitor`.
    let root = shared.layout.root.clone();
    let mut janitor = Janitor::new(
        JanitorConfig {
            cap: cfg.store_cap_bytes,
            floor: cfg.store_floor_bytes,
            max_age_ms: cfg.store_max_age_ms,
            min_age_ms: cfg.store_min_age_ms,
            period_ms: cfg.store_janitor_period_ms.max(1),
        },
        root.join("commands"),
        Box::new(move || platform::disk_free_bytes(&root)),
        shared.store_stats.clone(),
    );
    let pending = shared.layout.audit().join("pending");
    let (mut cache_fail, mut verdict_fail) = (Repeated::default(), Repeated::default());
    let mut seq = 0u64;
    let mut buf = VecDeque::new();
    // The engine's state changes with requests, every one of which brings the writer a verdict line.
    let save_state = || match catch_unwind(AssertUnwindSafe(|| shared.engine.save_state())) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log_line(&e),
        Err(_) => log_line("the engine panicked while saving its state"),
    };
    let mut state_saved = Instant::now();
    let mut state_due = false;
    loop {
        state_due |= shared.writer.drain(&mut buf) > 0;
        while let Some(op) = buf.pop_front() {
            match op {
                WriteOp::Put { key, entry } => {
                    if let Some(s) = store.as_mut() {
                        let line = match s.put(&key, &entry, platform::now_ms()) {
                            Ok(()) => cache_fail.worked("cache write"),
                            Err(e) => cache_fail.failed("cache write", &e, platform::now_ms()),
                        };
                        if let Some(line) = line {
                            log_line(&line);
                        }
                        janitor.wrote();
                    }
                    shared.sched.push(Event::Stored { key });
                }
                WriteOp::Touch(key) => {
                    if let Some(s) = store.as_mut() {
                        s.touch(&key, platform::now_ms());
                    }
                }
                WriteOp::Remove(key) => {
                    if let Some(s) = store.as_mut() {
                        s.remove(&key);
                    }
                }
                WriteOp::Verdict { time_ms, line } => {
                    let line = match log.append(time_ms, &line) {
                        Ok(_) => verdict_fail.worked("verdict log write"),
                        Err(e) => verdict_fail.failed("verdict log write", &e, platform::now_ms()),
                    };
                    if let Some(line) = line {
                        log_line(&line);
                    }
                }
                WriteOp::Audit(rec) => {
                    // One record per identity: the same rejection is not audited twice.
                    let name = format!("{}.rec", rec.key_hex);
                    let dest = pending.join(&name);
                    let seen = dest.exists()
                        || shared.layout.audit().join("done").join(&name).exists()
                        || shared.layout.audit().join("disagreed").join(&name).exists();
                    if !seen {
                        seq += 1;
                        let tmp = shared.layout.tmp().join(format!("audit-{}-{seq}", std::process::id()));
                        if fs::write(&tmp, rec.encode()).and_then(|_| fs::rename(&tmp, &dest)).is_err() {
                            let _ = fs::remove_file(&tmp);
                        }
                    }
                }
                WriteOp::Log(msg) => log_line(&msg),
                WriteOp::DiskWarning(on) => {
                    if let Some(s) = store.as_mut() {
                        janitor.set_disk_warning(s, on, platform::now_ms());
                    }
                }
                WriteOp::WarmUse(used) => warm_table.note(*used, platform::now_ms()),
                WriteOp::Quarantine(text) => {
                    let file = quarantine::file(&shared.layout);
                    if let Err(e) = quarantine::save(&text, &file, &shared.layout.tmp()) {
                        log_line(&format!("cannot write {}: {e}", file.display()));
                    }
                }
                WriteOp::Sync(reply) => {
                    if warm_table.dirty {
                        save_warm(&mut warm_table);
                    }
                    save_state();
                    reply.fill(())
                }
                WriteOp::Stop(reply) => {
                    if warm_table.dirty {
                        save_warm(&mut warm_table);
                    }
                    save_state();
                    reply.fill(());
                    return;
                }
            }
        }
        // Every check the engine answers changes the table; the file follows at a distance.
        let mut due = None;
        if warm_table.dirty {
            let since = warm_written.elapsed();
            if since >= warm::WRITE_EVERY {
                save_warm(&mut warm_table);
                warm_written = Instant::now();
            } else {
                due = Some(warm::WRITE_EVERY - since);
            }
        }
        if state_due {
            let since = state_saved.elapsed();
            if since >= warm::WRITE_EVERY {
                save_state();
                state_saved = Instant::now();
                state_due = false;
            } else {
                let left = warm::WRITE_EVERY - since;
                due = Some(due.map_or(left, |d: Duration| d.min(left)));
            }
        }
        // The janitor does one bounded step at a time, so queued writes never wait long for it.
        let wait = store.as_mut().map(|s| Duration::from_millis(janitor.tick(s, platform::now_ms()).clamp(1, 60_000)));
        shared.writer.park(match (wait, due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        });
    }
}

/// Open for as long as a request thread lives: a server that leaves waits for these.
pub(crate) struct Conn(Arc<Shared>);

impl Conn {
    pub fn new(shared: &Arc<Shared>) -> Conn {
        shared.conns.fetch_add(1, SeqCst);
        Conn(shared.clone())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.0.conns.fetch_sub(1, SeqCst);
    }
}

fn accept_main(shared: Arc<Shared>, listener: UnixListener) {
    for conn in listener.incoming() {
        // A server that is stopping still answers ("retry"): a connection that just
        // broke would look to the client like a server that died.
        if shared.closed.load(SeqCst) {
            break;
        }
        match conn {
            Ok(stream) => {
                let s = shared.clone();
                let conn = Conn::new(&shared);
                // On failure the stream is dropped and the client sends the request again.
                let _ = thread::Builder::new().name("lf-conn".into()).stack_size(256 * 1024).spawn(move || {
                    let _conn = conn;
                    serve_stream(s, stream)
                });
            }
            // Out of descriptors or similar: give running requests time to finish.
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Where a request came from and where its answer goes.
pub(crate) trait Peer {
    fn send(&mut self, frame: &[u8]) -> io::Result<()>;
    /// False once the client is known to be gone.
    fn alive(&mut self) -> bool;
    fn heartbeat(&mut self) -> io::Result<()>;
    /// Says that the request's check runs now (`proto::Response::Running`), for a client that asked
    /// (`proto::BEATS_ENV`).
    fn running(&mut self) -> io::Result<()>;
    fn transport(&self) -> &'static str;
    /// Sends a verdict (`proto::write_verdict`): in parts for a client that reads them.
    fn send_verdict(&mut self, exit_code: i32, stdout: &[u8], chunked: bool, chunk: usize) -> io::Result<()> {
        let mut frames = Vec::new();
        proto::write_verdict(&mut frames, exit_code, stdout, chunked, chunk)?;
        self.send(&frames)
    }
}

struct SocketPeer(UnixStream);

impl Peer for SocketPeer {
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.0.write_all(frame)
    }

    fn alive(&mut self) -> bool {
        let mut b = [0u8; 1];
        // SAFETY: a one-byte buffer we own; the descriptor is open for as long as `self` lives.
        let n = unsafe {
            libc::recv(self.0.as_raw_fd(), b.as_mut_ptr() as *mut libc::c_void, 1, libc::MSG_PEEK | libc::MSG_DONTWAIT)
        };
        if n == 0 {
            return false; // orderly close: the client exited or gave up
        }
        if n < 0 {
            let kind = io::Error::last_os_error().kind();
            return kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::Interrupted;
        }
        true
    }

    fn heartbeat(&mut self) -> io::Result<()> {
        self.0.write_all(&Response::Heartbeat.encode())
    }

    /// Straight from the output to the socket, part by part: no frame of the whole output is built.
    fn send_verdict(&mut self, exit_code: i32, stdout: &[u8], chunked: bool, chunk: usize) -> io::Result<()> {
        proto::write_verdict(&mut self.0, exit_code, stdout, chunked, chunk)
    }

    fn running(&mut self) -> io::Result<()> {
        self.0.write_all(&Response::Running.encode())
    }

    fn transport(&self) -> &'static str {
        "socket"
    }
}

fn serve_stream(shared: Arc<Shared>, mut stream: UnixStream) {
    let t0 = Instant::now();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let payload = match proto::read_frame(&mut stream, proto::REQUEST_MAGIC) {
        Ok(p) => p,
        Err(e) => {
            let _ = stream.write_all(&Response::Error(format!("bad request: {e}")).encode());
            return;
        }
    };
    // A wake-up connection made by the shutdown sequence sends nothing and is handled above.
    let mut peer = SocketPeer(stream);
    handle_payload(&shared, &payload, &mut peer, t0);
}

fn ask<T: Clone + Send + Sync>(shared: &Shared, make: impl FnOnce(Arc<Reply<T>>) -> Event) -> Option<T> {
    let reply = Arc::new(Reply::new());
    shared.sched.push(make(reply.clone()));
    reply.wait(Some(Duration::from_secs(5))).cloned()
}

pub(crate) fn handle_payload(shared: &Arc<Shared>, payload: &[u8], peer: &mut dyn Peer, t0: Instant) {
    let text = |t: Option<String>| match t {
        Some(t) => Response::Text(t),
        None => Response::Error("the scheduler did not answer".into()),
    };
    let resp = match Request::decode(payload) {
        Err(e) => Response::Error(e.to_string()),
        Ok(Request::Check(msg)) => {
            handle_check(shared, msg, peer, t0);
            return;
        }
        Ok(Request::Ping) => Response::Text("pong".into()),
        Ok(Request::Status) => text(ask(shared, |reply| Event::Status { reply, reset: false })),
        Ok(Request::StatusReset) => text(ask(shared, |reply| Event::Status { reply, reset: true })),
        Ok(Request::Cancel(id)) => text(ask(shared, |reply| Event::Cancel { id, reply })),
        Ok(Request::Shed) => text(ask(shared, |reply| Event::Shed { reply })),
        Ok(Request::QuarantineClear) => text(ask(shared, |reply| Event::QuarantineClear { reply })),
        Ok(Request::Shutdown) => text(ask(shared, |reply| Event::Shutdown { reply: Some(reply) })),
        Ok(Request::Profile(dir)) => match crate::prof::dump(std::path::Path::new(&dir)) {
            Ok(j) => Response::Text(j.to_string()),
            Err(e) => Response::Error(e),
        },
        // On this request thread: it must answer when the scheduler does not.
        Ok(Request::Stacks(dir)) => match crate::prof::stacks(std::path::Path::new(&dir), "leanfastd stacks") {
            Ok(j) => Response::Text(j.to_string()),
            Err(e) => Response::Error(e),
        },
    };
    let _ = peer.send(&resp.encode());
}

struct Logged<'a> {
    seq: u64,
    key: Option<&'a Key>,
    file: &'a str,
    cwd: &'a str,
    exit_code: Option<i32>,
    path: AnswerPath,
    check_id: Option<u64>,
    queue_ms: Option<f64>,
    run_ms: Option<f64>,
    stats_json: &'a str,
    audit: bool,
    reason: &'a str,
    deps: &'a str,
    deps_files: Option<lf_core::roots::Cost>,
    hold: Option<&'a Holds>,
    mem: Option<(u64, i64)>,
    mem_thread: Option<u64>,
    mem_peak_limit: Option<(u64, u64)>,
    events: u16,
}

/// Open from just before a request's answer is sent until its verdict line is queued; see
/// [`Server::flush`].
struct Answering<'a>(&'a Shared);

impl<'a> Answering<'a> {
    fn new(shared: &'a Shared) -> Self {
        shared.answering.fetch_add(1, SeqCst);
        Answering(shared)
    }
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.0.answering.fetch_sub(1, SeqCst);
    }
}

/// Open from before a request goes to the scheduler until its answer has been sent: a server that
/// leaves for a restart waits for these.
struct Waiting<'a>(&'a Shared);

impl<'a> Waiting<'a> {
    fn new(shared: &'a Shared) -> Self {
        shared.waiting.fetch_add(1, SeqCst);
        Waiting(shared)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, SeqCst);
    }
}

/// The lines of the attempts of this request's check that ended without an answer while the check
/// runs again in the server: path "memory_retry" (stopped for memory) or "rerun" (the engine
/// declined or panicked), with the attempt's own figures and reason. Not answers.
fn log_interim(shared: &Shared, peer: &dyn Peer, t0: Instant, slot: &Slot, blank: &Logged<'_>) {
    let mut stopped = std::collections::VecDeque::new();
    slot.interim.take_all(&mut stopped);
    for o in stopped {
        let l = Logged {
            path: o.path,
            stats_json: &o.stats_json,
            check_id: Some(o.check_id),
            queue_ms: Some(o.queue_ms),
            run_ms: Some(o.run_ms),
            reason: &o.reason,
            hold: Some(&o.hold),
            mem: o.mem,
            mem_thread: o.mem_thread,
            mem_peak_limit: o.mem_peak_limit,
            events: o.events,
            ..*blank
        };
        log_verdict(shared, peer, t0, &Pre::default(), l);
    }
}

fn log_verdict(shared: &Shared, peer: &dyn Peer, t0: Instant, pre: &Pre, l: Logged<'_>) {
    let time_ms = platform::now_ms();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let hold: Option<Vec<(&str, f64)>> =
        l.hold.map(|h| HOLDS.iter().zip(h).filter(|(_, d)| !d.is_zero()).map(|(name, d)| (*name, ms(*d))).collect());
    let mut pre_ms = Vec::with_capacity(PRE.len());
    for (i, d) in pre.0.iter().enumerate() {
        if let Some(d) = d {
            shared.counters.pre_ns[i].fetch_add(d.as_nanos() as u64, Relaxed);
            pre_ms.push((PRE[i], ms(*d)));
        }
    }
    let events: Vec<&str> = EVENTS.iter().enumerate().filter(|(i, _)| l.events & (1 << i) != 0).map(|(_, e)| *e).collect();
    let line = Verdict {
        time_ms,
        seq: l.seq,
        key: l.key,
        file: l.file,
        cwd: l.cwd,
        exit_code: l.exit_code,
        duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
        path: l.path,
        check_id: l.check_id,
        queue_ms: l.queue_ms,
        run_ms: l.run_ms,
        stats_json: l.stats_json,
        audit: l.audit,
        reason: l.reason,
        transport: peer.transport(),
        deps: l.deps,
        hold_ms: hold.as_deref(),
        pre_ms: &pre_ms,
        deps_files: l.deps_files,
        mem: l.mem.map(|(last, peak)| (last as i64, peak)),
        mem_thread: l.mem_thread,
        mem_peak_limit: l.mem_peak_limit,
        events: &events,
    }
    .to_line();
    shared.writer.push(WriteOp::Verdict { time_ms, line });
}

/// Sends a verdict: in parts to a client that reads them (`proto::CHUNKS_ENV`); to one that does not,
/// whole if its frame fits the limit (`proto::MAX_FRAME`), else an internal error (70) that says so
/// (such a client would fail on the frame anyway: "frame too large").
fn send_verdict(shared: &Shared, peer: &mut dyn Peer, seq: u64, file: &str, chunked: bool, exit_code: i32, stdout: &[u8]) {
    let limit = shared.frame_limit;
    if !chunked && proto::verdict_frame_len(stdout.len()) - 8 > limit {
        let reason = format!(
            "internal error: the output ({} bytes) is larger than one answer frame ({limit} bytes) and this client does not read it in parts (request {seq}); use a newer leanfast client; this file could not be checked",
            stdout.len()
        );
        shared.log(format!("request {seq} ({file}): {reason}"));
        let _ = peer.send(&Response::Killed { exit_code: sched::INTERNAL_ERROR, reason }.encode());
        return;
    }
    let chunk = proto::CHUNK.min(limit / 2).max(1);
    if let Err(e) = peer.send_verdict(exit_code, stdout, chunked, chunk) {
        if stdout.len() > chunk {
            shared.log(format!("request {seq} ({file}): the verdict ({} bytes of output) was not delivered: {e}", stdout.len()));
        }
    }
}

fn handle_check(shared: &Arc<Shared>, mut msg: CheckMsg, peer: &mut dyn Peer, t0: Instant) {
    let t_in = Instant::now();
    let before = msg.env.len();
    msg.env.retain(|(k, _)| k != lf_core::proto::SUSPECT_ENV);
    let handed_suspect = msg.env.len() != before;
    let before = msg.env.len();
    msg.env.retain(|(k, _)| k != lf_core::proto::BEATS_ENV);
    // the client tells a running check's end from a queued one's: it is told when the check runs
    let beats = msg.env.len() != before;
    let before = msg.env.len();
    msg.env.retain(|(k, _)| k != lf_core::proto::CHUNKS_ENV);
    // the client reads a large output in parts (`proto::Response::Chunk`)
    let chunked = msg.env.len() != before;
    // the run time of this request's check in servers that left before answering it (`RAN_ENV`)
    let carried: Option<u64> = msg.env.iter().find(|(k, _)| k == lf_core::proto::RAN_ENV).map(|(_, v)| v.parse().unwrap_or(0));
    msg.env.retain(|(k, _)| k != lf_core::proto::RAN_ENV);
    let retry = |reason: &str, ran_ms: u64| match carried {
        Some(_) => Response::RetryRan { instance: shared.salt, reason: reason.into(), ran_ms },
        None => Response::Retry { instance: shared.salt, reason: reason.into() },
    };
    let mut pre = Pre::default();
    pre.set(READ, t_in.saturating_duration_since(t0));
    let cfg = &shared.cfg;
    let seq = shared.counters.requests.fetch_add(1, Relaxed) + 1;
    // `-DNAME=VALUE`... then the file, as the client sends them
    let file = msg.argv.last().cloned().unwrap_or_default();
    let options: Option<Vec<String>> = msg.argv[..msg.argv.len().saturating_sub(1)]
        .iter()
        .map(|a| a.strip_prefix("-D").filter(|o| o.find('=').is_some_and(|i| i > 0)).map(str::to_string))
        .collect();
    let cwd = msg.cwd.clone();
    let blank = Logged {
        seq,
        key: None,
        file: &file,
        cwd: &cwd,
        exit_code: None,
        path: AnswerPath::Error,
        check_id: None,
        queue_ms: None,
        run_ms: None,
        stats_json: "",
        audit: false,
        reason: "",
        deps: "",
        deps_files: None,
        hold: None,
        mem: None,
        mem_thread: None,
        mem_peak_limit: None,
        events: 0,
    };

    if shared.restarting.load(SeqCst) {
        let reason = "the server is restarting";
        let _answering = Answering::new(shared);
        shared.count(AnswerPath::Retry);
        let _ = peer.send(&retry(reason, carried.unwrap_or(0)).encode());
        log_verdict(shared, peer, t0, &pre, Logged { path: AnswerPath::Retry, reason, ..blank });
        return;
    }
    if shared.stopping.load(SeqCst) {
        let reason = "the server is shutting down";
        let _answering = Answering::new(shared);
        shared.count(AnswerPath::Retry);
        let _ = peer.send(&retry(reason, carried.unwrap_or(0)).encode());
        log_verdict(shared, peer, t0, &pre, Logged { path: AnswerPath::Retry, reason, ..blank });
        return;
    }
    let refused: Result<Vec<(String, String)>, String> = if options.is_none() || file.is_empty() || file.starts_with('-') {
        Err("arguments other than -DNAME=VALUE options and a single file".into())
    } else {
        cfg.admit_env(&msg.cwd, &msg.env)
    };
    let t_admitted = Instant::now();
    pre.set(ADMIT, t_admitted.duration_since(t_in));
    let identity_env = match refused {
        Ok(env) => env,
        Err(why) => {
            // The server's configuration does not cover this request (`expected_cwd`, `expected_lean_path`,
            // `env_expected`): no engine runs, and no verdict is guessed.
            shared.counters.errors.fetch_add(1, Relaxed);
            let reason = format!("not served: {why} (request {seq}); this file could not be checked");
            let lean_path = msg.env.iter().find(|(k, _)| k == "LEAN_PATH").map(|(_, v)| v.as_str());
            let bug = Bug { seq, argv: &msg.argv, cwd: &msg.cwd, lean_path, contents: Some(&msg.contents) };
            let reason = file_bug(shared, &bug, sched::INTERNAL_ERROR, &reason, None, None, "internal-error");
            let _answering = Answering::new(shared);
            shared.count(AnswerPath::Error);
            let _ = peer.send(&Response::Killed { exit_code: sched::INTERNAL_ERROR, reason: reason.clone() }.encode());
            let l = Logged { exit_code: Some(sched::INTERNAL_ERROR), reason: &reason, ..blank };
            log_verdict(shared, peer, t0, &pre, l);
            return;
        }
    };

    let argv = msg.argv;
    let req = CheckRequest {
        id: 0,
        file_name: file.clone(),
        contents: msg.contents,
        main_module: msg.main_module,
        cwd: msg.cwd,
        env: msg.env,
        options: options.unwrap_or_default(),
    };

    // Dependencies by content: the engine's fingerprint if it has one, else the static roots; a search
    // path with any other root makes the request uncacheable.
    let cost_before = lf_core::roots::cost_on_this_thread();
    let fingerprint = catch_unwind(AssertUnwindSafe(|| shared.engine.dependency_fingerprint(&req))).unwrap_or(None);
    let cost = lf_core::roots::cost_on_this_thread().since(cost_before);
    let t_fingerprint = Instant::now();
    pre.set(DEPS, t_fingerprint.duration_since(t_admitted));
    let deps_files = (cost != lf_core::roots::Cost::default()).then_some(cost);
    let lean_path = req.env_var("LEAN_PATH").unwrap_or("");
    let roots = if fingerprint.is_none() { cfg.static_roots_of(&req.cwd, lean_path) } else { None };
    let deps = match (&fingerprint, &roots) {
        (Some(fp), _) => Deps::Fingerprint(fp),
        (None, Some(roots)) => Deps::StaticRoots(roots),
        (None, None) => Deps::Unknown { cwd: &req.cwd, lean_path },
    };
    // `include_str` reads a file that is in no part of the key: such a file's result is not kept (the
    // engine keys the commands that use it on the file's content)
    let reads_files = req.contents.windows(b"include_str".len()).any(|w| w == b"include_str");
    // a module compile's answer carries the files it wrote, which the cache does not keep
    let compile = argv.iter().any(|a| a.starts_with(lf_core::proto::COMPILE_ARG));
    let cacheable = cfg.result_cache && deps.cacheable() && !reads_files && !compile;
    let deps_label = deps.label();
    let key = Identity {
        contents: &req.contents,
        argv: &argv,
        main_module: req.main_module.as_deref(),
        env: &identity_env,
        toolchain_id: &cfg.toolchain_id,
        generation: &cfg.deps_fingerprint,
        deps,
        engine_id: cfg.effective_engine_id(),
    }
    .key();
    pre.set(KEY, t_fingerprint.elapsed());
    let blank = Logged { key: Some(&key), deps: deps_label, deps_files, ..blank };

    let marked = verdict::sample(&key, seq, shared.salt, cfg.audit_fraction);
    // Everything an audit needs is copied before the request moves to the scheduler.
    let audit_base = marked.then(|| AuditRecord {
        key_hex: key.hex(),
        time_ms: platform::now_ms(),
        file_name: file.clone(),
        cwd: req.cwd.clone(),
        env: req.env.clone(),
        main_module: req.main_module.clone(),
        contents: req.contents.clone(),
        stdout: Vec::new(),
        exit_code: 0,
        path: String::new(),
    });
    let mark_for_audit = |base: AuditRecord, stdout: &[u8], exit_code: i32, path: AnswerPath| {
        shared.counters.audit_marked.fetch_add(1, Relaxed);
        shared.writer.push(WriteOp::Audit(Box::new(AuditRecord {
            stdout: stdout.to_vec(),
            exit_code,
            path: path.as_str().to_string(),
            ..base
        })));
    };

    if cacheable {
        let t_lookup = Instant::now();
        let found = cache::lookup(&shared.layout, &key);
        let t_found = Instant::now();
        pre.set(CACHE, t_found.duration_since(t_lookup));
        match found {
            Lookup::Hit(entry) => {
                pre.rest(t_in, t_found);
                shared.store_stats.hits.fetch_add(1, Relaxed);
                let _answering = Answering::new(shared);
                shared.count(AnswerPath::Cache);
                send_verdict(shared, peer, seq, &file, chunked, entry.exit_code, &entry.stdout);
                shared.writer.push(WriteOp::Touch(key));
                let audit = entry.exit_code == 1 && audit_base.is_some();
                if let (true, Some(base)) = (audit, audit_base) {
                    mark_for_audit(base, &entry.stdout, entry.exit_code, AnswerPath::Cache);
                }
                log_verdict(
                    shared,
                    peer,
                    t0,
                    &pre,
                    Logged { exit_code: Some(entry.exit_code), path: AnswerPath::Cache, audit, ..blank },
                );
                return;
            }
            Lookup::Corrupt => {
                shared.store_stats.corrupt.fetch_add(1, Relaxed);
                shared.writer.push(WriteOp::Remove(key));
            }
            Lookup::Miss => {}
        }
        shared.store_stats.misses.fetch_add(1, Relaxed);
    } else {
        shared.counters.uncacheable.fetch_add(1, Relaxed);
    }

    // For a bug bundle, should the check end in an internal error.
    let bug_copy = cfg.bug_dir.is_some().then(|| (req.contents.clone(), req.env_var("LEAN_PATH").map(str::to_string)));
    let slot = Arc::new(Slot { ran_before: Duration::from_millis(carried.unwrap_or(0)), ..Slot::new(req.env_var("LEAN_PATH").unwrap_or("")) });
    pre.rest(t_in, slot.sent);
    let _waiting = Waiting::new(shared);
    let deps = fingerprint.map(Arc::<str>::from);
    if handed_suspect {
        shared.log(format!("request {seq} ({file}): handed over as a suspect of a crash or stall in another server; it runs alone and isolated"));
    }
    shared.sched.push(Event::Submit { key, req, slot: slot.clone(), cacheable, deps, warm: false, suspect: handed_suspect });

    let heartbeat = Duration::from_millis(cfg.heartbeat_ms);
    let mut last_beat = Instant::now();
    // what the client was last told: that the check runs (`Peer::running`), at once when it starts,
    // then with each heartbeat; a check held for another run is queued again
    let mut told_running = false;
    let answer: &Answer = loop {
        let got = slot.reply.wait(Some(Duration::from_millis(200)));
        log_interim(shared, peer, t0, &slot, &blank);
        if let Some(a) = got {
            break a;
        }
        let mut gone = !peer.alive();
        let running = beats && slot.running.load(SeqCst);
        let started = running && !told_running;
        told_running &= running;
        if !gone && (started || (cfg.heartbeat_ms > 0 && last_beat.elapsed() >= heartbeat)) && shared.scheduler_alive() {
            gone = if running { peer.running() } else { peer.heartbeat() }.is_err();
            last_beat = Instant::now();
            told_running = running;
        }
        if gone {
            // Nobody waits for this answer any more: the scheduler cancels the check unless another
            // client shares it.
            let _answering = Answering::new(shared);
            shared.counters.clients_gone.fetch_add(1, Relaxed);
            shared.count(AnswerPath::Abandoned);
            shared.sched.push(Event::Leave { slot: slot.clone() });
            pre.add_scheduler_parts(&slot);
            log_verdict(shared, peer, t0, &pre, Logged { path: AnswerPath::Abandoned, ..blank });
            return;
        }
    };

    let o = &answer.outcome;
    let _answering = Answering::new(shared);
    pre.add_scheduler_parts(&slot);
    let timing = Logged {
        check_id: Some(o.check_id),
        queue_ms: Some(o.queue_ms),
        run_ms: Some(o.run_ms),
        reason: &o.reason,
        hold: Some(&o.hold),
        mem: o.mem,
        mem_thread: o.mem_thread,
        mem_peak_limit: o.mem_peak_limit,
        events: o.events,
        ..blank
    };
    match o.kind {
        OutcomeKind::Verdict => {
            let path = if answer.joined && o.path == AnswerPath::Engine { AnswerPath::Shared } else { o.path };
            shared.count(path);
            send_verdict(shared, peer, seq, &file, chunked, o.exit_code, &o.stdout);
            let audit = o.exit_code == 1 && audit_base.is_some();
            if let (true, Some(base)) = (audit, audit_base) {
                mark_for_audit(base, &o.stdout, o.exit_code, path);
            }
            let stats_json = if path == AnswerPath::Engine { o.stats_json.as_str() } else { "" };
            log_verdict(shared, peer, t0, &pre, Logged { exit_code: Some(o.exit_code), path, stats_json, audit, ..timing });
        }
        OutcomeKind::Killed => {
            shared.count(o.path);
            // Every answer without a verdict but a cancel the client or an operator asked for, and the
            // machine's capacity: a bug bundle with the file's bytes.
            let asked = o.path == AnswerPath::Cancelled && o.events & sched::QUARANTINE_HIT == 0;
            let reason = if !asked && o.path != AnswerPath::Capacity {
                let (contents, lean_path) = match &bug_copy {
                    Some((c, l)) => (Some(c.as_slice()), l.as_deref()),
                    None => (None, None),
                };
                let bug = Bug { seq, argv: &argv, cwd: &cwd, lean_path, contents };
                // an answer from the quarantine ran no check
                let hit = o.events & sched::QUARANTINE_HIT != 0;
                let kind = match o.path {
                    _ if hit => "quarantine",
                    AnswerPath::Timeout => "timeout",
                    // its own threads touched more than its limit, or it ran alone in the solo lane
                    AnswerPath::Memory if o.events & (sched::MEMORY_CULPRIT | sched::CHECK_LIMIT) != 0 => "memory-culprit",
                    AnswerPath::Memory => "memory-victim",
                    _ => "killed",
                };
                file_bug(shared, &bug, o.exit_code, &o.reason, (!hit).then_some(o.check_id), None, kind)
            } else {
                o.reason.clone()
            };
            let _ = peer.send(&Response::Killed { exit_code: o.exit_code, reason }.encode());
            log_verdict(shared, peer, t0, &pre, Logged { exit_code: Some(o.exit_code), path: o.path, ..timing });
        }
        OutcomeKind::Error => {
            shared.count(AnswerPath::Error);
            let (contents, lean_path) = match &bug_copy {
                Some((c, l)) => (Some(c.as_slice()), l.as_deref()),
                None => (None, None),
            };
            let bug = Bug { seq, argv: &argv, cwd: &cwd, lean_path, contents };
            let kind = if o.attach.is_some() { "stall" } else { "internal-error" };
            let reason = file_bug(shared, &bug, o.exit_code, &o.reason, Some(o.check_id), o.attach.as_deref(), kind);
            let _ = peer.send(&Response::Killed { exit_code: o.exit_code, reason }.encode());
            let l = Logged { exit_code: Some(o.exit_code), path: AnswerPath::Error, stats_json: &o.stats_json, ..timing };
            log_verdict(shared, peer, t0, &pre, l);
        }
        OutcomeKind::Retry => {
            shared.count(AnswerPath::Retry);
            let ran = slot.ran_total_ms.load(SeqCst).max(carried.unwrap_or(0));
            let _ = peer.send(&retry(&o.reason, ran).encode());
            log_verdict(shared, peer, t0, &pre, Logged { path: AnswerPath::Retry, ..timing });
        }
    }
}

struct Bug<'a> {
    seq: u64,
    argv: &'a [String],
    cwd: &'a str,
    lean_path: Option<&'a str>,
    contents: Option<&'a [u8]>,
}

/// Files a bug bundle (`bug_dir`) for an answer without a verdict and returns the reason to answer:
/// `reason`, and a second line that says where the bundle is. On the request thread, before the answer
/// is sent. One per file per server life: a file filed already gets a note in that bundle, and an answer
/// from the quarantine just that bundle's line.
fn file_bug(shared: &Shared, bug: &Bug, exit_code: i32, reason: &str, check_id: Option<u64>, attach: Option<&std::path::Path>, kind: &'static str) -> String {
    if !shared.bundles.enabled() {
        return reason.to_string();
    }
    let file = bug.argv.last().cloned().unwrap_or_default();
    let mut job = crate::bundles::Job {
        about: vec![format!("(request {})", bug.seq)],
        file,
        contents: bug.contents.map(<[u8]>::to_vec),
        argv: bug.argv.to_vec(),
        cwd: bug.cwd.to_string(),
        lean_path: bug.lean_path.map(str::to_string),
        exit_code,
        reason: reason.to_string(),
        request_id: Some(bug.seq),
        check_id,
        extra: Vec::new(),
        attach: attach.map(std::path::Path::to_path_buf),
        after_request: None,
        quarantine_hit: kind == "quarantine",
        kind,
    };
    if let Some(id) = check_id {
        // The scheduler's line about the failure goes through the writer thread: give it a moment.
        let t = Instant::now();
        while !lf_core::bugs::logged_since(id, 0) && t.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // the memory decisions name a check as "ID (FILE)"
        job.about = vec![format!("check {id} "), format!("(check {id})"), format!("{id} ({})", job.file)];
    }
    match shared.bundles.file_now(job) {
        Some(line) => format!("{reason}\n{line}"),
        None => reason.to_string(),
    }
}

/// Hands the filing thread a bundle for a file the server before this one left behind: one taken to
/// have crashed it, the culprit of its memory exit, or one in flight when its watchdog ended it. Its
/// bytes if they were kept (`crashlog::bytes_file`), the journal's account (`crash-journal.txt`) and
/// the log so far.
pub(crate) fn file_bug_from_journal(shared: &Shared, kind: &'static str, hash: &lf_core::identity::Key, file: &str, exit_code: i32, reason: String, journal: &[String]) {
    if !shared.bundles.enabled() {
        return;
    }
    let contents = fs::read(crate::crashlog::bytes_file(&shared.layout.root, hash)).ok();
    let job = crate::bundles::Job {
        kind,
        file: file.to_string(),
        contents,
        exit_code,
        reason,
        extra: vec![("crash-journal.txt", journal.iter().map(|l| format!("{l}\n")).collect())],
        about: vec![file.to_string()],
        ..Default::default()
    };
    shared.bundles.file_later(job);
}

/// Reads up to `limit` bytes of a small file (spool requests).
pub(crate) fn read_small(path: &std::path::Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    fs::File::open(path)?.take(limit).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod repeated_tests {
    use super::Repeated;

    #[test]
    fn a_repeated_failure_is_logged_once_a_minute_with_a_count() {
        let mut r = Repeated::default();
        assert_eq!(r.worked("cache write"), None);
        assert_eq!(r.failed("cache write", &"disk full", 1000).as_deref(), Some("cache write failed: disk full"));
        for t in [2000, 30_000, 60_999] {
            assert_eq!(r.failed("cache write", &"disk full", t), None);
        }
        assert_eq!(r.failed("cache write", &"disk full", 61_000).as_deref(), Some("cache write failed: disk full (3 more since the last line)"));
        assert_eq!(r.failed("cache write", &"disk full", 62_000), None);
        assert_eq!(r.worked("cache write").as_deref(), Some("cache write works again (1 more failures since the last line)"));
        assert_eq!(r.worked("cache write"), None);
        assert_eq!(r.failed("cache write", &"disk full", 63_000).as_deref(), Some("cache write failed: disk full"));
    }
}
