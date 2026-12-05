//! Watchdog for an engine that runs inside the server process. Host programs use it; the engines
//! built into this crate run Lean in other processes and need none.
//!
//! [`watch`] wraps the engine (so that the watchdog knows whether checks are running, and so that
//! `status` shows the engine's counters) and starts one thread that looks at the engine every
//! `period`. When it finds the engine stuck it logs why and ends the process with [`EXIT_RESTART`];
//! a supervisor starts a fresh one, and clients that were waiting send their requests to it.
//!
//! What ends the process:
//! - `probe_failures` probes in a row did not answer: some thread sits on a process-wide lock of the
//!   engine. One failed probe proves nothing on a machine that is short of processor time.
//! - A header pass (the import of one header) has been in progress for longer than `import_limit`.
//! - `abandoned_limit` check threads were given up on. Each still runs or is blocked, so this waits
//!   for a moment without running checks, at most [`DRAIN`].
//! - A canary check did not come back within `canary_timeout`, not counting the time during which
//!   a header pass was in progress (the canary may be waiting for it; the import limit covers that).
//!   A canary that comes back with the wrong answer is logged and counted, nothing more.
//!
//! Durations are counted in time the watchdog thread itself saw pass, each look contributing at most
//! two periods: after the process was stopped or the machine slept, nothing looks overdue.
//!
//! Toward the engine the watchdog thread holds no lock and waits for none: it reads counters, the
//! probe is bounded by its timeout, and the canary runs on a thread of its own that is never joined.

use lf_core::config::Config;
use lf_core::json::Json;
use lf_core::platform;
use lf_core::sync::Reply;
use lf_core::{CancelToken, CheckRequest, CheckResponse, Engine};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// Exit status that asks the supervisor for a fresh process (`EX_TEMPFAIL`).
pub const EXIT_RESTART: i32 = 75;

/// How long a restart for abandoned threads waits for a moment without running checks.
pub const DRAIN: Duration = Duration::from_secs(60);

/// Canary checks get ids from here up: far from the server's, which count from 1.
const CANARY_ID: u64 = 1 << 63;

/// What the watchdog reads from an engine besides [`Engine`]. No method may wait for a lock that a
/// check thread can hold.
pub trait Vitals: Send + Sync + 'static {
    /// False: a process-wide structure of the engine did not answer within `timeout`.
    fn healthy(&self, timeout: Duration) -> bool;
    /// The age of the oldest header pass in progress, if one is. (The name is from the time when the
    /// engine had one import lock.)
    fn import_lock_held(&self) -> Option<Duration>;
    /// Check threads stopped by force since start.
    fn killed_threads(&self) -> u64;
    /// Check threads given up on since start; each is still running or blocked.
    fn abandoned_threads(&self) -> u64;
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Time between two looks; zero: no watchdog thread, only the counters in `status`.
    pub period: Duration,
    pub probe_timeout: Duration,
    pub probe_failures: u32,
    /// Zero: no limit.
    pub import_limit: Duration,
    /// Zero: no limit.
    pub abandoned_limit: u64,
    /// A canary runs when no check has been running for this long; zero: no canary.
    pub canary_idle: Duration,
    pub canary_timeout: Duration,
    /// The server's socket and spool directory: where the restart sign is left before the process
    /// ends, so that clients wait for the next server.
    pub restart_sign: Option<(PathBuf, Option<PathBuf>)>,
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Settings {
        Settings {
            period: Duration::from_millis(cfg.watchdog_period_ms),
            probe_timeout: Duration::from_millis(cfg.watchdog_probe_timeout_ms),
            probe_failures: cfg.watchdog_probe_failures.max(1),
            import_limit: Duration::from_millis(cfg.watchdog_import_ms),
            abandoned_limit: cfg.watchdog_abandoned_threads,
            canary_idle: Duration::from_millis(cfg.watchdog_canary_idle_ms),
            canary_timeout: Duration::from_millis(cfg.watchdog_canary_timeout_ms),
            restart_sign: Some((cfg.socket.clone(), cfg.spool.clone())),
        }
    }
}

#[derive(Default)]
struct Counters {
    /// Checks inside the engine, canaries not counted.
    running: AtomicU64,
    /// When the engine last had nothing to do or a canary ended, in milliseconds since `epoch`.
    idle_since_ms: AtomicU64,
    probes: AtomicU64,
    probe_failures: AtomicU64,
    canaries: AtomicU64,
    canary_failures: AtomicU64,
    canary_running: AtomicBool,
    /// How long the last finished canary took, plus one; 0: none yet.
    canary_last_ms: AtomicU64,
    stop: AtomicBool,
}

struct State {
    epoch: Instant,
    c: Counters,
    /// The checks inside the engine: 0 for a free slot, else the check's id plus one, with `KILLED`
    /// once `kill` was called for it. A check that finds no free slot is counted until it returns.
    inside: Box<[AtomicU64]>,
}

/// Slots of `State::inside`: more than the check threads a server ever has, given-up ones included.
const INSIDE: usize = 256;
const KILLED: u64 = 1 << 63;

impl State {
    fn new() -> State {
        State { epoch: Instant::now(), c: Counters::default(), inside: (0..INSIDE).map(|_| AtomicU64::new(0)).collect() }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

/// The engine as the server sees it. Every [`Engine`] method goes to the wrapped engine; a method
/// added to the trait later must be passed on here too.
pub struct Watched {
    engine: Arc<dyn Engine>,
    vitals: Arc<dyn Vitals>,
    state: Arc<State>,
    watching: bool,
    thread: Option<Thread>,
}

/// A check's stay inside the engine, with its slot in `State::inside` if it got one.
struct Leave<'a>(&'a State, Option<usize>);

impl State {
    fn enter(&self, id: u64) -> Leave<'_> {
        self.c.running.fetch_add(1, SeqCst);
        let mark = (id + 1) & !KILLED;
        let slot = self.inside.iter().position(|s| s.compare_exchange(0, mark, SeqCst, SeqCst).is_ok());
        Leave(self, slot)
    }

    /// A check given up on by the server is no longer counted as running: its thread may never come
    /// back, and the watchdog waits for a moment with nothing running. Exactly one of this and the
    /// check's return takes it off the count.
    fn killed(&self, id: u64) {
        let mark = (id + 1) & !KILLED;
        for s in self.inside.iter() {
            if s.compare_exchange(mark, mark | KILLED, SeqCst, SeqCst).is_ok() {
                self.c.idle_since_ms.store(self.now_ms(), SeqCst);
                self.c.running.fetch_sub(1, SeqCst);
                return;
            }
        }
    }
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let counted = self.1.is_none_or(|i| self.0.inside[i].swap(0, SeqCst) & KILLED == 0);
        self.0.c.idle_since_ms.store(self.0.now_ms(), SeqCst);
        if counted {
            self.0.c.running.fetch_sub(1, SeqCst);
        }
    }
}

impl Engine for Watched {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        let _leave = self.state.enter(req.id);
        self.engine.check(req, cancel)
    }

    fn check_isolated(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        let _leave = self.state.enter(req.id);
        self.engine.check_isolated(req, cancel)
    }

    fn kill(&self, id: u64) {
        self.state.killed(id);
        self.engine.kill(id)
    }

    fn dependency_fingerprint(&self, req: &CheckRequest) -> Option<String> {
        self.engine.dependency_fingerprint(req)
    }

    fn save_state(&self) -> Result<(), String> {
        self.engine.save_state()
    }

    fn check_memory(&self, id: u64) -> Option<u64> {
        self.engine.check_memory(id)
    }

    fn external_memory(&self) -> u64 {
        self.engine.external_memory()
    }

    fn release_memory(&self) {
        self.engine.release_memory()
    }

    fn releasing(&self) -> bool {
        self.engine.releasing()
    }

    fn pause_store_writes(&self, paused: bool) {
        self.engine.pause_store_writes(paused)
    }

    fn header_pass_age(&self) -> Option<Duration> {
        self.vitals.import_lock_held().or_else(|| self.engine.header_pass_age())
    }

    fn status_json(&self) -> Option<String> {
        let c = &self.state.c;
        let mut j = Json::obj()
            .with("killed_threads", self.vitals.killed_threads())
            .with("abandoned_threads", self.vitals.abandoned_threads())
            .with("header_pass_ms", self.vitals.import_lock_held().map(|d| d.as_millis() as u64))
            .with("checks_running", c.running.load(SeqCst));
        j = if self.watching {
            j.with(
                "watchdog",
                Json::obj()
                    .with("probes", c.probes.load(SeqCst))
                    .with("probe_failures", c.probe_failures.load(SeqCst))
                    .with("canaries", c.canaries.load(SeqCst))
                    .with("canary_failures", c.canary_failures.load(SeqCst))
                    .with("canary_running", c.canary_running.load(SeqCst))
                    .with("canary_last_ms", c.canary_last_ms.load(SeqCst).checked_sub(1)),
            )
        } else {
            j.with("watchdog", Json::Null)
        };
        if let Some(own) = self.engine.status_json() {
            j = j.with("own", Json::parse(&own).unwrap_or(Json::Str(own)));
        }
        Some(j.to_string())
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.state.c.stop.store(true, SeqCst);
        if let Some(t) = &self.thread {
            t.unpark();
        }
    }
}

/// Wraps `engine` and starts its watchdog, which ends the process with [`EXIT_RESTART`] when it finds
/// the engine stuck.
pub fn watch(engine: Arc<dyn Engine>, vitals: Arc<dyn Vitals>, settings: Settings) -> Arc<Watched> {
    let sign = settings.restart_sign.clone();
    watch_with(engine, vitals, settings, Box::new(move |why| exit_for_restart(why, sign.as_ref())))
}

/// As [`watch`], with a replaceable last step. The watchdog thread ends when `on_stuck` returns.
pub fn watch_with(
    engine: Arc<dyn Engine>,
    vitals: Arc<dyn Vitals>,
    settings: Settings,
    on_stuck: Box<dyn Fn(&str) + Send>,
) -> Arc<Watched> {
    let state = Arc::new(State::new());
    let watching = !settings.period.is_zero();
    let mut thread = None;
    if watching {
        let mut monitor = Monitor::new(engine.clone(), vitals.clone(), state.clone(), settings, own_lean_env());
        let spawned = thread::Builder::new().name("lf-watchdog".into()).spawn(move || loop {
            thread::park_timeout(monitor.s.period);
            if monitor.state.c.stop.load(SeqCst) {
                return;
            }
            if let Some(why) = monitor.look(Instant::now()) {
                on_stuck(&why);
                return;
            }
        });
        match spawned {
            Ok(handle) => thread = Some(handle.thread().clone()),
            Err(e) => log(&format!("watchdog: cannot start its thread: {e}")),
        }
    }
    Arc::new(Watched { engine, vitals, state, watching: thread.is_some(), thread })
}

fn secs(ms: u64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

fn log(msg: &str) {
    platform::write_stderr(&format!("{} leanfastd: {msg}\n", platform::rfc3339(platform::now_ms())));
}

fn exit_for_restart(why: &str, sign: Option<&(PathBuf, Option<PathBuf>)>) -> ! {
    log(&format!("watchdog: {why}; exiting with status {EXIT_RESTART} for a restart"));
    crate::crashlog::mark_left(&format!("watchdog: {why}"), true);
    // The clients' connections break when the process ends; the sign tells those that arrive next.
    if let Some((socket, spool)) = sign {
        lf_core::restart::record(socket, "watchdog", why, None);
        lf_core::restart::mark(Some(socket), spool.as_deref());
    }
    platform::exit_now(EXIT_RESTART)
}

/// This process's own `LEAN*` variables, as a client started in the same environment would send them.
fn own_lean_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k.starts_with("LEAN"))
        .collect();
    env.sort();
    env
}

enum CanaryResult {
    Good,
    /// The engine declined, answered something else, or panicked: what it said.
    Bad(String),
}

struct CanaryOutcome {
    result: CanaryResult,
    took: Duration,
}

struct Canary {
    reply: Arc<Reply<CanaryOutcome>>,
    /// Time it has been out while no header pass was in progress, on the watchdog's own clock.
    waited_ms: u64,
}

struct Monitor {
    engine: Arc<dyn Engine>,
    vitals: Arc<dyn Vitals>,
    state: Arc<State>,
    s: Settings,
    env: Vec<(String, String)>,
    last_look: Instant,
    /// Time this thread saw pass: the sum of the steps between looks, each at most two periods.
    seen_ms: u64,
    failed_probes: u32,
    /// The age of the oldest header pass in progress, on the same clock.
    import_ms: u64,
    import_held: bool,
    drain_since_ms: Option<u64>,
    canary: Option<Canary>,
    canary_number: u64,
    last_complaint: String,
}

impl Monitor {
    fn new(engine: Arc<dyn Engine>, vitals: Arc<dyn Vitals>, state: Arc<State>, s: Settings, env: Vec<(String, String)>) -> Self {
        Monitor {
            engine,
            vitals,
            state,
            s,
            env,
            last_look: Instant::now(),
            seen_ms: 0,
            failed_probes: 0,
            import_ms: 0,
            import_held: false,
            drain_since_ms: None,
            canary: None,
            canary_number: 0,
            last_complaint: String::new(),
        }
    }

    /// One look at the engine. `Some(why)`: the engine is stuck.
    fn look(&mut self, now: Instant) -> Option<String> {
        let held = self.vitals.import_lock_held();
        let real = now.saturating_duration_since(self.last_look);
        self.last_look = now;
        let step = real.min(self.s.period * 2).as_millis() as u64;
        self.seen_ms += step;

        match held {
            Some(age) => {
                // The engine's age of the oldest pass, but no more than this thread saw pass since it
                // first saw one: when the oldest pass ends, the next oldest counts with its own age,
                // and a process that was stopped does not find its passes overdue.
                let seen = if self.import_held { self.import_ms + step } else { step };
                self.import_ms = (age.as_millis() as u64).min(seen);
                self.import_held = true;
                let limit = self.s.import_limit.as_millis() as u64;
                if limit > 0 && self.import_ms > limit {
                    return Some(format!("a header pass has been in progress for {} (limit {})", secs(self.import_ms), secs(limit)));
                }
            }
            None => {
                self.import_held = false;
                self.import_ms = 0;
            }
        }

        let c = &self.state.c;
        c.probes.fetch_add(1, SeqCst);
        if self.vitals.healthy(self.s.probe_timeout) {
            self.failed_probes = 0;
        } else {
            self.failed_probes += 1;
            c.probe_failures.fetch_add(1, SeqCst);
            let (n, of, ms) = (self.failed_probes, self.s.probe_failures, self.s.probe_timeout.as_millis());
            if n >= of {
                return Some(format!("{n} probes in a row got no answer from the engine's shared structures within {ms} ms"));
            }
            log(&format!("watchdog: probe {n} of {of} got no answer within {ms} ms"));
        }

        let abandoned = self.vitals.abandoned_threads();
        if self.s.abandoned_limit > 0 && abandoned < self.s.abandoned_limit && self.drain_since_ms.is_some() {
            // The engine's reaper stopped one since, one ended, or one went inert (all its threads
            // parked in a futex): no restart.
            log(&format!(
                "watchdog: check threads given up on and still running: {abandoned}, under the limit of {} again; no restart",
                self.s.abandoned_limit
            ));
            self.drain_since_ms = None;
        }
        if self.s.abandoned_limit > 0 && abandoned >= self.s.abandoned_limit {
            let running = c.running.load(SeqCst);
            let since = match self.drain_since_ms {
                Some(since) => since,
                None => {
                    log(&format!(
                        "watchdog: check threads given up on: {abandoned} (limit {}); restarting when no check runs, \
                         at the latest in {} s",
                        self.s.abandoned_limit,
                        DRAIN.as_secs()
                    ));
                    self.drain_since_ms = Some(self.seen_ms);
                    // Not at this look: a thread given up a moment ago may yet go inert (parked by
                    // the allocation hook) or be stopped by the engine's reaper.
                    return self.look_at_canary(held.is_some(), step);
                }
            };
            if running == 0 || self.seen_ms - since >= DRAIN.as_millis() as u64 {
                return Some(format!("check threads given up on and still in the process: {abandoned}"));
            }
        }

        self.look_at_canary(held.is_some(), step)
    }

    fn look_at_canary(&mut self, import_held: bool, step: u64) -> Option<String> {
        let c = &self.state.c;
        let Some(canary) = &mut self.canary else {
            let idle_ms = self.state.now_ms().saturating_sub(c.idle_since_ms.load(SeqCst));
            let wanted = !self.s.canary_idle.is_zero() && self.drain_since_ms.is_none();
            if wanted && c.running.load(SeqCst) == 0 && idle_ms >= self.s.canary_idle.as_millis() as u64 {
                self.start_canary();
            }
            return None;
        };
        if let Some(outcome) = canary.reply.get() {
            c.canary_running.store(false, SeqCst);
            c.canary_last_ms.store(outcome.took.as_millis() as u64 + 1, SeqCst);
            c.idle_since_ms.store(self.state.now_ms(), SeqCst);
            match &outcome.result {
                CanaryResult::Good => self.last_complaint.clear(),
                CanaryResult::Bad(what) => {
                    c.canary_failures.fetch_add(1, SeqCst);
                    if *what != self.last_complaint {
                        log(&format!("watchdog: the canary check came back wrong: {what}"));
                        self.last_complaint = what.clone();
                    }
                }
            }
            self.canary = None;
            return None;
        }
        if !import_held {
            canary.waited_ms += step;
        }
        let limit = self.s.canary_timeout.as_millis() as u64;
        if canary.waited_ms > limit {
            return Some(format!("a canary check did not come back within {}", secs(limit)));
        }
        None
    }

    fn start_canary(&mut self) {
        // Fresh text every time, also across restarts: neither the engine's store nor an interpreter
        // cache may answer it.
        let n = platform::now_ms().max(self.canary_number + 1);
        self.canary_number = n;
        let c = &self.state.c;
        let req = CheckRequest {
            id: CANARY_ID + c.canaries.load(SeqCst),
            file_name: "leanfast-canary.lean".into(),
            contents: format!("def leanfastCanary{n} : Nat := {n}\n#eval leanfastCanary{n}\n").into_bytes(),
            main_module: None,
            // Empty: the server's own working directory.
            cwd: String::new(),
            env: self.env.clone(),
            options: Vec::new(),
        };
        let want = format!("{n}\n").into_bytes();
        // Its waiter is this thread: the canary's end brings the next look forward.
        let reply = Arc::new(Reply::new());
        let (engine, reply2) = (self.engine.clone(), reply.clone());
        let spawned = thread::Builder::new().name("lf-canary".into()).spawn(move || {
            let started = Instant::now();
            let result = match catch_unwind(AssertUnwindSafe(|| engine.check(&req, &CancelToken::new()))) {
                Ok(r) if r.fallback => CanaryResult::Bad(format!("declined: {}", r.stats_json)),
                Ok(r) if r.exit_code == 0 && r.stdout == want => CanaryResult::Good,
                Ok(r) => {
                    let text = String::from_utf8_lossy(&r.stdout[..r.stdout.len().min(300)]).into_owned();
                    CanaryResult::Bad(format!("exit code {}, output {text:?}", r.exit_code))
                }
                Err(_) => CanaryResult::Bad("the engine panicked".into()),
            };
            reply2.fill(CanaryOutcome { result, took: started.elapsed() });
        });
        match spawned {
            Ok(_) => {
                c.canaries.fetch_add(1, SeqCst);
                c.canary_running.store(true, SeqCst);
                self.canary = Some(Canary { reply, waited_ms: 0 });
            }
            Err(e) => {
                log(&format!("watchdog: cannot start a canary thread: {e}"));
                c.idle_since_ms.store(self.state.now_ms(), SeqCst);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lf_core::sync::Stack;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU32;

    const ANSWER: u32 = 0;
    const WRONG: u32 = 1;
    const DECLINE: u32 = 2;
    /// Does not return before it is cancelled or released.
    const HANG: u32 = 3;
    /// Does not return before it is released.
    const DEAF: u32 = 4;

    #[derive(Default)]
    struct Fake {
        sick: AtomicBool,
        /// 0: the import lock is free; otherwise how long it has been held, in milliseconds, plus one.
        import: AtomicU64,
        killed: AtomicU64,
        abandoned: AtomicU64,
        mode: AtomicU32,
        release: AtomicBool,
        texts: Stack<String>,
        ids: Stack<u64>,
    }

    impl Fake {
        fn texts(&self) -> Vec<String> {
            let mut out = VecDeque::new();
            self.texts.take_all(&mut out);
            out.into()
        }

        fn hold_import(&self, secs: u64) {
            self.import.store(secs * 1000 + 1, SeqCst);
        }
    }

    impl Engine for Fake {
        fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
            let text = String::from_utf8(req.contents.clone()).unwrap();
            self.texts.push(text.clone());
            self.ids.push(req.id);
            // What Lean prints for `def NAME : Nat := N` / `#eval NAME`.
            let answer = || {
                let n = text.lines().next().unwrap().rsplit(' ').next().unwrap().to_string();
                CheckResponse::verdict(format!("{n}\n").into_bytes(), 0)
            };
            match self.mode.load(SeqCst) {
                ANSWER => answer(),
                WRONG => CheckResponse::verdict(b"0\n".to_vec(), 0),
                DECLINE => CheckResponse::decline("not today"),
                mode => {
                    while !self.release.load(SeqCst) && !(mode == HANG && cancel.is_cancelled()) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    if cancel.is_cancelled() {
                        CheckResponse::decline("interrupted")
                    } else {
                        answer()
                    }
                }
            }
        }

        fn status_json(&self) -> Option<String> {
            Some("{\"states\":3}".into())
        }
    }

    impl Vitals for Fake {
        fn healthy(&self, _timeout: Duration) -> bool {
            !self.sick.load(SeqCst)
        }

        fn import_lock_held(&self) -> Option<Duration> {
            self.import.load(SeqCst).checked_sub(1).map(Duration::from_millis)
        }

        fn killed_threads(&self) -> u64 {
            self.killed.load(SeqCst)
        }

        fn abandoned_threads(&self) -> u64 {
            self.abandoned.load(SeqCst)
        }
    }

    fn settings() -> Settings {
        Settings {
            period: Duration::from_secs(5),
            probe_timeout: Duration::from_millis(1),
            probe_failures: 3,
            import_limit: Duration::from_secs(60),
            abandoned_limit: 2,
            canary_idle: Duration::ZERO,
            canary_timeout: Duration::from_secs(30),
            restart_sign: None,
        }
    }

    /// A monitor looked through by hand, on a clock the test moves.
    struct Rig {
        fake: Arc<Fake>,
        m: Monitor,
        t: Instant,
    }

    impl Rig {
        fn new(s: Settings) -> Rig {
            let fake = Arc::new(Fake::default());
            let state = Arc::new(State::new());
            let mut m = Monitor::new(fake.clone(), fake.clone(), state, s, vec![("LEAN_X".into(), "1".into())]);
            let t = Instant::now();
            m.last_look = t;
            Rig { fake, m, t }
        }

        /// The next look, `secs` later.
        fn look_after(&mut self, secs: u64) -> Option<String> {
            self.t += Duration::from_secs(secs);
            self.m.look(self.t)
        }

        /// The next look, one period later.
        fn look(&mut self) -> Option<String> {
            self.look_after(5)
        }

        fn n(&self, f: impl Fn(&Counters) -> &AtomicU64) -> u64 {
            f(&self.m.state.c).load(SeqCst)
        }

        /// Real time for the canary thread to end, or for the engine to count as idle.
        fn settle(&self) {
            let end = Instant::now() + Duration::from_secs(10);
            while self.m.canary.as_ref().is_some_and(|c| c.reply.get().is_none()) {
                assert!(Instant::now() < end, "the canary thread did not end");
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn with_canary() -> Settings {
        Settings { canary_idle: Duration::from_millis(2), ..settings() }
    }

    #[test]
    fn probes_must_fail_in_a_row() {
        let mut r = Rig::new(settings());
        assert_eq!(r.look(), None);
        r.fake.sick.store(true, SeqCst);
        assert_eq!((r.look(), r.look()), (None, None));
        r.fake.sick.store(false, SeqCst);
        assert_eq!(r.look(), None);
        r.fake.sick.store(true, SeqCst);
        assert_eq!((r.look(), r.look()), (None, None));
        let why = r.look().expect("the third failure in a row");
        assert!(why.contains("3 probes in a row"), "{why}");
        assert_eq!((r.n(|c| &c.probes), r.n(|c| &c.probe_failures)), (7, 5));
    }

    #[test]
    fn one_import_that_does_not_end() {
        let mut r = Rig::new(settings());
        // Another holder at every look: imports come and go.
        for _ in 0..40 {
            r.fake.hold_import(1);
            assert_eq!(r.look(), None);
        }
        r.fake.import.store(0, SeqCst);
        assert_eq!(r.look(), None);
        // One holder: 5, 10, ... seconds at successive looks.
        for k in 1..=12 {
            r.fake.hold_import(5 * k);
            assert_eq!(r.look(), None, "held for {} s", 5 * k);
        }
        r.fake.hold_import(65);
        let why = r.look().expect("over the limit");
        assert!(why.contains("a header pass has been in progress for 65.0 s (limit 60.0 s)"), "{why}");

        let mut r = Rig::new(Settings { import_limit: Duration::ZERO, ..settings() });
        for k in 1..=100 {
            r.fake.hold_import(5 * k);
            assert_eq!(r.look(), None);
        }
    }

    #[test]
    fn a_check_given_up_on_stops_counting_once() {
        let state = State::new();
        let running = || state.c.running.load(SeqCst);
        let (a, b) = (state.enter(1), state.enter(2));
        assert_eq!(running(), 2);
        // Killed while inside, returns later: counted off at the kill, not again at the return.
        state.killed(1);
        assert_eq!(running(), 1);
        state.killed(1);
        assert_eq!(running(), 1);
        drop(a);
        assert_eq!(running(), 1);
        // Returns first, killed afterwards: nothing more to count off.
        drop(b);
        state.killed(2);
        assert_eq!(running(), 0);
        // The slots are free again; a check that finds none is counted until it returns.
        let all: Vec<_> = (0..INSIDE as u64 + 1).map(|i| state.enter(100 + i)).collect();
        assert_eq!(running(), INSIDE as u64 + 1);
        state.killed(100 + INSIDE as u64);
        assert_eq!(running(), INSIDE as u64 + 1);
        drop(all);
        assert_eq!(running(), 0);
    }

    /// Header passes overlap: when the oldest ends, the next oldest counts with its own age, not with
    /// the time since the first one began.
    #[test]
    fn overlapping_header_passes_count_each_by_its_own_age() {
        // P1 from 0 to 50 s, P2 from 20 to 70 s: each under the minute, together 70 s.
        let mut r = Rig::new(settings());
        for t in (5..=70).step_by(5) {
            r.fake.hold_import(if t <= 50 { t } else { t - 20 });
            assert_eq!(r.look(), None, "at {t} s");
        }
        // P2 from 20 s again, but it goes on past its minute after P1 has ended.
        let mut r = Rig::new(settings());
        for t in (5..=80).step_by(5) {
            r.fake.hold_import(if t <= 50 { t } else { t - 20 });
            assert_eq!(r.look(), None, "at {t} s");
        }
        r.fake.hold_import(65);
        let why = r.look().expect("the second pass is over the limit");
        assert!(why.contains("a header pass has been in progress for 65.0 s (limit 60.0 s)"), "{why}");
    }

    #[test]
    fn time_the_process_did_not_run_does_not_count() {
        let mut r = Rig::new(settings());
        r.fake.hold_import(5);
        assert_eq!(r.look(), None);
        // The process is stopped for an hour (or the machine sleeps) while the lock is held.
        r.fake.hold_import(3605);
        assert_eq!(r.look_after(3600), None);
        // The holder has had 15 s as far as the watchdog saw; it gets the rest of its minute.
        for k in 1..=9 {
            r.fake.hold_import(3605 + 5 * k);
            assert_eq!(r.look(), None, "look {k} after the pause");
        }
        r.fake.hold_import(3655);
        assert!(r.look().is_some());
    }

    #[test]
    fn abandoned_threads_wait_for_a_quiet_moment() {
        let mut r = Rig::new(settings());
        r.fake.abandoned.store(1, SeqCst);
        assert_eq!(r.look(), None);
        r.fake.abandoned.store(2, SeqCst);
        r.m.state.c.running.store(1, SeqCst);
        assert_eq!((r.look(), r.look()), (None, None));
        r.m.state.c.running.store(0, SeqCst);
        let why = r.look().expect("nothing runs");
        assert!(why.contains("still in the process: 2"), "{why}");

        // Checks keep running: not for longer than DRAIN.
        let mut r = Rig::new(settings());
        r.fake.abandoned.store(3, SeqCst);
        r.m.state.c.running.store(2, SeqCst);
        for _ in 0..12 {
            assert_eq!(r.look(), None);
        }
        assert!(r.look().is_some());

        let mut r = Rig::new(Settings { abandoned_limit: 0, ..settings() });
        r.fake.abandoned.store(50, SeqCst);
        assert_eq!(r.look(), None);
    }

    #[test]
    fn given_up_threads_that_go_inert_by_the_next_look_cause_no_restart() {
        // The third given-up check is seen at one look; by the next, the engine's reaper found all its
        // threads parked in a futex (inert) and no longer counts it: no restart, even with nothing
        // running.
        let mut r = Rig::new(settings());
        r.fake.abandoned.store(r.m.s.abandoned_limit, SeqCst);
        assert_eq!(r.look(), None, "not at the look that first sees the limit");
        r.fake.abandoned.store(r.m.s.abandoned_limit - 1, SeqCst);
        assert_eq!(r.look(), None);
        assert!(r.m.drain_since_ms.is_none());
        // Over the limit again: a fresh look first, then the restart once nothing runs.
        r.fake.abandoned.store(r.m.s.abandoned_limit, SeqCst);
        assert_eq!(r.look(), None);
        assert!(r.look().is_some());
    }

    #[test]
    fn a_canary_runs_when_nothing_else_does_with_fresh_text_each_time() {
        let mut r = Rig::new(with_canary());
        r.m.state.c.running.store(1, SeqCst);
        r.settle();
        assert_eq!((r.look(), r.n(|c| &c.canaries)), (None, 0), "a check is running");
        r.m.state.c.running.store(0, SeqCst);
        for round in 1..=3 {
            r.settle();
            assert_eq!(r.look(), None);
            assert_eq!(r.n(|c| &c.canaries), round, "started when idle");
            r.settle();
            assert_eq!(r.look(), None);
            assert!(r.m.canary.is_none() && !r.m.state.c.canary_running.load(SeqCst));
        }
        assert_eq!(r.n(|c| &c.canary_failures), 0);
        assert!(r.n(|c| &c.canary_last_ms) >= 1);
        let texts = r.fake.texts();
        assert_eq!(texts.len(), 3);
        assert!(texts[0] != texts[1] && texts[1] != texts[2] && texts[0] != texts[2], "{texts:?}");
        assert!(texts[0].starts_with("def leanfastCanary") && texts[0].contains("\n#eval leanfastCanary"), "{texts:?}");
        let mut ids = VecDeque::new();
        r.fake.ids.take_all(&mut ids);
        assert!(ids.iter().all(|id| *id >= CANARY_ID), "{ids:?}");

        // No canary while a restart for abandoned threads is pending.
        r.fake.abandoned.store(2, SeqCst);
        r.m.state.c.running.store(1, SeqCst);
        r.settle();
        assert_eq!(r.look(), None);
        r.m.state.c.running.store(0, SeqCst);
        assert_eq!(r.n(|c| &c.canaries), 3);
    }

    #[test]
    fn a_wrong_canary_is_counted_and_nothing_more() {
        for mode in [WRONG, DECLINE] {
            let mut r = Rig::new(with_canary());
            r.fake.mode.store(mode, SeqCst);
            for _ in 0..2 {
                r.settle();
                assert_eq!(r.look(), None);
                r.settle();
                assert_eq!(r.look(), None);
            }
            assert_eq!((r.n(|c| &c.canaries), r.n(|c| &c.canary_failures)), (2, 2));
        }
    }

    #[test]
    fn a_canary_that_does_not_come_back() {
        let mut r = Rig::new(with_canary());
        r.fake.mode.store(DEAF, SeqCst);
        r.settle();
        assert_eq!(r.look(), None);
        assert_eq!(r.n(|c| &c.canaries), 1);
        for _ in 0..6 {
            assert_eq!(r.look(), None);
        }
        let why = r.look().expect("35 s after its start");
        assert!(why.contains("canary check did not come back within 30.0 s"), "{why}");
        r.fake.release.store(true, SeqCst);
    }

    #[test]
    fn a_canary_waiting_behind_an_import_is_not_blamed() {
        let mut r = Rig::new(Settings { import_limit: Duration::ZERO, ..with_canary() });
        r.fake.mode.store(DEAF, SeqCst);
        r.settle();
        assert_eq!(r.look(), None);
        // A check arrives and imports for a long time; the canary waits behind it.
        for k in 1..=40 {
            r.fake.hold_import(5 * k);
            assert_eq!(r.look(), None);
        }
        // The import ends and the canary runs.
        r.fake.import.store(0, SeqCst);
        assert_eq!(r.look(), None);
        r.fake.release.store(true, SeqCst);
        r.settle();
        assert_eq!(r.look(), None);
        assert!(r.m.canary.is_none());
        assert_eq!((r.n(|c| &c.canaries), r.n(|c| &c.canary_failures)), (1, 0));

        // One that still does not come back gets the usual time from when the lock is free.
        let mut r = Rig::new(Settings { import_limit: Duration::ZERO, ..with_canary() });
        r.fake.mode.store(DEAF, SeqCst);
        r.settle();
        assert_eq!(r.look(), None);
        for k in 1..=40 {
            r.fake.hold_import(5 * k);
            assert_eq!(r.look(), None);
        }
        r.fake.import.store(0, SeqCst);
        for _ in 0..6 {
            assert_eq!(r.look(), None);
        }
        assert!(r.look().is_some());
        r.fake.release.store(true, SeqCst);
    }

    fn status(w: &Watched) -> Json {
        Json::parse(&w.status_json().unwrap()).unwrap()
    }

    #[test]
    fn the_wrapper_passes_checks_on_and_reports_the_engines_counters() {
        let fake = Arc::new(Fake::default());
        fake.killed.store(2, SeqCst);
        fake.abandoned.store(1, SeqCst);
        fake.mode.store(HANG, SeqCst);
        let w = watch_with(fake.clone(), fake.clone(), Settings { period: Duration::ZERO, ..settings() }, Box::new(|_| {}));
        let st = status(&w);
        assert_eq!(st.get("killed_threads").unwrap().as_u64(), Some(2));
        assert_eq!(st.get("abandoned_threads").unwrap().as_u64(), Some(1));
        assert_eq!(st.get("header_pass_ms"), Some(&Json::Null));
        assert_eq!(st.get("checks_running").unwrap().as_u64(), Some(0));
        assert_eq!(st.get("watchdog"), Some(&Json::Null), "no watchdog thread with a zero period");
        assert_eq!(st.get("own").unwrap().get("states").unwrap().as_u64(), Some(3));
        fake.hold_import(2);
        assert_eq!(status(&w).get("header_pass_ms").unwrap().as_u64(), Some(2000));

        let req = CheckRequest {
            id: 7,
            file_name: "a.lean".into(),
            contents: b"x".to_vec(),
            main_module: None,
            cwd: "/".into(),
            env: Vec::new(),
            options: Vec::new(),
        };
        let cancel = CancelToken::new();
        let (w2, cancel2) = (w.clone(), cancel.clone());
        let check = thread::spawn(move || w2.check(&req, &cancel2));
        let end = Instant::now() + Duration::from_secs(10);
        while status(&w).get("checks_running").unwrap().as_u64() != Some(1) {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
        cancel.cancel();
        assert!(check.join().unwrap().fallback);
        assert_eq!(status(&w).get("checks_running").unwrap().as_u64(), Some(0));
        assert_eq!(fake.texts(), ["x"]);
    }

    #[test]
    fn the_watchdog_thread_reports_a_stuck_engine_and_runs_canaries() {
        let fake = Arc::new(Fake::default());
        let said: Arc<Stack<String>> = Arc::new(Stack::default());
        let said2 = said.clone();
        let s = Settings {
            period: Duration::from_millis(5),
            probe_failures: 2,
            canary_idle: Duration::from_millis(10),
            ..settings()
        };
        let w = watch_with(fake.clone(), fake.clone(), s, Box::new(move |why| said2.push(why.to_string())));
        let num = |w: &Watched, key: &str| status(w).get("watchdog").unwrap().get(key).unwrap().as_u64().unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while num(&w, "canaries") < 3 {
            assert!(Instant::now() < end, "{}", status(&w));
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(num(&w, "canary_failures"), 0);
        assert!(said.is_empty());
        fake.sick.store(true, SeqCst);
        while said.is_empty() {
            assert!(Instant::now() < end, "{}", status(&w));
            thread::sleep(Duration::from_millis(2));
        }
        let mut out = VecDeque::new();
        said.take_all(&mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("2 probes in a row"), "{out:?}");
        assert!(num(&w, "probe_failures") >= 2);
    }
}
