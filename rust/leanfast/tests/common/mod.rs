//! Shared test support: scratch directories, a scripted engine, a fake stock binary (for the audit
//! and the stock engine; it notes every run in `stock-ran`, which no client may cause), client runs.
#![allow(dead_code)]

use leanfastd::{Server, ServerOptions};
use lf_core::config::Config;
use lf_core::json::Json;
use lf_core::{CancelToken, CheckRequest, CheckResponse, Engine};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const REAL_LEAN: &str = "/home/claude/tc/lean-4.33.1-linux/bin/lean";

pub fn real_lean() -> Option<PathBuf> {
    let p = std::env::var_os("LEANFAST_TEST_LEAN").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(REAL_LEAN));
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipped: no stock lean at {}", p.display());
        None
    }
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A scratch directory with a ready configuration. Paths stay short: a Unix socket path is limited to
/// about 100 bytes.
pub struct Scratch {
    pub dir: PathBuf,
    pub cfg: Config,
    /// The status a server of this scratch wanted to leave with for a fresh process (0: none did).
    /// The tests' servers run inside the test process, so they report it instead of exiting.
    pub left: Arc<AtomicU64>,
    /// How many verdict lines existed at each server start: request numbers restart with the server.
    starts: std::sync::Mutex<Vec<usize>>,
}

impl Scratch {
    pub fn new() -> Scratch {
        let n = NEXT.fetch_add(1, SeqCst);
        let dir = std::env::temp_dir().join(format!("lf{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let stock = dir.join("fake-lean");
        fs::write(&stock, format!("#!/bin/sh\necho \"$*\" >> {}\necho \"stock:$*\"\nexit 7\n", dir.join("stock-ran").display())).unwrap();
        fs::set_permissions(&stock, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = Config {
            socket: dir.join("s"),
            spool: Some(dir.join("spool")),
            store: dir.join("store"),
            store_cap_bytes: 1 << 30,
            store_floor_bytes: 0,
            concurrency: 4,
            stock_lean: stock,
            toolchain_id: "test-toolchain".into(),
            deps_fingerprint: "test-deps".into(),
            engine: "fake".into(),
            audit_fraction: 0.0,
            cancel_grace_s: 5.0,
            // a test's `cancel_grace_s` is the grace of every cancel unless it sets this one
            cancel_grace_no_memory_s: 0.0,
            // The memory watchdog reads the test process's own footprint unless a test replaces it.
            memory_soft_bytes: 0,
            memory_hard_bytes: 0,
            // Tests of the limits choose between the plain rules (this) and the escalation.
            memory_drain_s: 0.0,
            // The lanes' limits by machine are for tests that ask for them.
            memory_check_auto: false,
            memory_solo_auto: false,
            // A second server on the same store would run checks of its own before the test's.
            warm_headers: 0,
            ..Config::default()
        };
        Scratch { dir, cfg, left: Default::default(), starts: Default::default() }
    }

    pub fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    /// Writes `work/NAME` and returns the name.
    pub fn file(&self, name: &str, contents: &str) -> String {
        let p = self.work().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, contents).unwrap();
        name.to_string()
    }

    pub fn start(&self, engine: Arc<dyn Engine>) -> Server {
        self.start_with(engine, ServerOptions::default())
    }

    pub fn start_with(&self, engine: Arc<dyn Engine>, mut opts: ServerOptions) -> Server {
        self.starts.lock().unwrap().push(self.verdict_lines().len());
        if opts.on_restart.is_none() {
            let left = self.left.clone();
            opts.on_restart = Some(Arc::new(move |code| left.store(code as u64, SeqCst)));
        }
        // the limits a test sets are not clamped to this machine's memory
        opts.machine_memory = 0;
        Server::start_with(self.cfg.clone(), engine, opts).unwrap()
    }

    fn verdict_lines(&self) -> Vec<Json> {
        let mut out = Vec::new();
        let Ok(dir) = fs::read_dir(self.cfg.store.join("verdicts")) else { return out };
        let mut files: Vec<PathBuf> = dir.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            for line in fs::read_to_string(f).unwrap().lines() {
                out.push(Json::parse(line).unwrap());
            }
        }
        out
    }

    /// A `leanfast` command in `work/` with a clean environment pointing at this scratch server.
    pub fn client(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leanfast"));
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("LEAN") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.work())
            .env("LEANFAST_SOCKET", &self.cfg.socket)
            .env("LEANFAST_TRANSPORT", "socket")
            // Most tests want to see at once what a client does without a server.
            .env("LEANFAST_WAIT_MS", "0")
            .stdin(Stdio::null());
        c
    }

    /// As `client`, but one that sends its request again for `wait_ms` while no server answers.
    pub fn patient_client(&self, wait_ms: u64) -> Command {
        let mut c = self.client();
        c.env("LEANFAST_WAIT_MS", wait_ms.to_string()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    pub fn run(&self, args: &[&str]) -> Ran {
        Ran::from(self.client().args(args).output().unwrap())
    }

    pub fn spawn(&self, args: &[&str]) -> Child {
        self.client().args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    /// What the fake stock binary was run with, one line per run.
    pub fn stock_runs(&self) -> String {
        fs::read_to_string(self.dir.join("stock-ran")).unwrap_or_default()
    }

    /// The answer of a client that found no server for `wait_ms`.
    pub fn no_server(&self, wait_ms: u64) -> Ran {
        let secs = wait_ms as f64 / 1000.0;
        let line = format!("no verdict: the server at {} did not answer within {secs} s", self.cfg.socket.display());
        Ran { stdout: String::new(), stderr: format!("leanfast: {line}\n"), code: Some(75) }
    }

    /// The verdict log's lines, parsed, after everything queued so far has been written.
    pub fn verdicts(&self, server: &Server) -> Vec<Json> {
        server.flush();
        self.verdicts_on_disk()
    }

    /// The verdict log's lines as they are on disk (complete once a server has stopped), without the
    /// "progress" lines of retries (`with_progress_on_disk`).
    pub fn verdicts_on_disk(&self) -> Vec<Json> {
        let mut out = self.with_progress_on_disk();
        out.retain(|v| v.get("path").and_then(Json::as_str) != Some("progress"));
        out
    }

    /// The verdict log's lines as they are on disk, "progress" lines too.
    pub fn with_progress_on_disk(&self) -> Vec<Json> {
        let mut out = self.verdict_lines();
        // In order of arrival: a request thread answers its client before it queues the line, so
        // the file's order can differ under load.
        let mut bounds = self.starts.lock().unwrap().clone();
        bounds.push(out.len());
        for w in bounds.windows(2) {
            out[w[0]..w[1]].sort_by_key(|v| v.get("seq").and_then(Json::as_u64));
        }
        out
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !thread::panicking() {
            // Only the audit runs stock Lean in these tests' servers, and no client ever does.
            let ran = self.stock_runs();
            assert!(ran.is_empty() || self.cfg.audit_fraction > 0.0, "stock Lean was run: {ran}");
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

impl From<Output> for Ran {
    fn from(o: Output) -> Ran {
        Ran {
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            code: o.status.code(),
        }
    }
}

pub fn paths(verdicts: &[Json]) -> Vec<String> {
    verdicts.iter().map(|v| v.get("path").and_then(Json::as_str).unwrap_or("?").to_string()).collect()
}

pub fn status(server: &Server) -> Json {
    Json::parse(&server.status()).unwrap()
}

pub fn num(j: &Json, path: &[&str]) -> u64 {
    let mut cur = j;
    for p in path {
        cur = cur.get(p).unwrap_or_else(|| panic!("no {p} in {j}"));
    }
    cur.as_u64().unwrap_or_else(|| panic!("{path:?} is not a number in {j}"))
}

/// Polls until `pred` holds; panics after ten seconds.
pub fn wait_for(what: &str, mut pred: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !pred() {
        assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Replaces a file in one step, as a careful writer of a watched file would.
pub fn write_atomically(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).unwrap();
    fs::rename(&tmp, path).unwrap();
}

pub fn killed(code: i32, reason: &str) -> Ran {
    Ran { stdout: String::new(), stderr: format!("leanfast: {reason}\n"), code: Some(code) }
}

/// The answer for a file that could not be checked.
pub fn internal_error(reason: &str) -> Ran {
    killed(70, &format!("internal error: {reason}; this file could not be checked"))
}

/// Server options whose per-thread figures are the engine's `own=N`, and whose footprint is what
/// those threads hold over an idle footprint of 10 bytes (the server scales the figures down to the
/// footprint's growth: `with_fake_footprint` after this sets the footprint by hand instead).
pub fn counting_threads(engine: &Arc<FakeEngine>, opts: ServerOptions) -> ServerOptions {
    let (e, f) = (engine.clone(), engine.clone());
    ServerOptions { thread_memory: Arc::new(move || e.thread_memory()), footprint: Arc::new(move || Some(10 + f.own_total())), ..opts }
}

pub fn stop(server: Server) {
    server.shutdown();
    server.join();
}

/// An engine scripted by the checked file's first line:
/// `sleep MS` (stops early when cancelled), `hang MS` (ignores cancellation), `headerhang MS` (in its
/// header pass for MS, then out of it for MS, ignoring cancellation throughout), `panic`, `die` (a panic
/// that escapes the server's catch and ends the check thread), `decline [REASON]`, `exit N`,
/// `printpath [MS]` (prints `LEAN_PATH` after MS milliseconds), `rewrite PATH` (rewrites that file
/// while the check runs), `flaky` (declines, but not in `check_isolated`), `flakypanic` (panics, but
/// not in `check_isolated`), `futexwait MS` (works for the check, as the embedded engine's threads
/// do in `lf_core::threadmem`, and waits in a futex for MS milliseconds or until cancelled: a stall),
/// `taggedhang MS` (works for the check and sleeps MS, ignoring cancellation), `big N` (N bytes of
/// output, `FakeEngine::big_output`, with exit code 1).
/// A third word `mem=N` makes it report N live bytes for the check while it runs (not while
/// `memory_hidden` is set); a fourth word `grow=R` adds R bytes for every millisecond since its start.
/// `own=N` (and `owngrow=R`) is the fresh memory the check's own threads touched, as
/// `thread_memory` gives it (nothing while `threads_hidden` is set; 0 for a check without `own=`).
/// Otherwise it answers exit code 0. The output names the file and its size; its stats carry the
/// figures at its end (`memEndBytes`, `threadMemBytes`) where it has them.
/// A check of the warm-up (by its file name) first sleeps `warm_ms`, less when cancelled, and is
/// scripted by its last import: `import exit.3` is `exit 3`.
#[derive(Default)]
pub struct FakeEngine {
    pub calls: AtomicUsize,
    /// Of `calls`, those through `check_isolated`.
    pub isolated_calls: AtomicUsize,
    pub cancels_seen: AtomicUsize,
    pub kills: AtomicUsize,
    /// Refused stop signals by reason, as the embedded engine's status reports them.
    pub refusals: [AtomicU64; 6],
    /// Index sets queued in the background, as the embedded engine's status reports them.
    pub index_sets_queued: AtomicU64,
    pub active: AtomicUsize,
    pub max_active: AtomicUsize,
    /// Fingerprint dependencies by content: the `content` file of every `LEAN_PATH` root.
    pub fingerprints: bool,
    /// What the engine claims to hold in child processes.
    pub external: AtomicU64,
    pub releases: AtomicUsize,
    /// 1 while the server has asked for no store writes, 2 after it lifted that.
    pub store_paused: AtomicUsize,
    pub warm_ms: AtomicU64,
    pub memory_hidden: AtomicBool,
    /// The host does not count memory by thread: `thread_memory` gives nothing.
    pub threads_hidden: AtomicBool,
    /// `sleep MS` returns at once: what a check that ran long in the server before is in the next one.
    pub no_sleep: AtomicBool,
    /// File name, contents, working directory and `LEAN_PATH` of every check, in order.
    pub seen: std::sync::Mutex<Vec<[String; 4]>>,
    /// The id of every check, in order.
    pub seen_ids: std::sync::Mutex<Vec<u64>>,
    /// Per check: bytes at its start, bytes more per millisecond, the start.
    memory: std::sync::Mutex<std::collections::HashMap<u64, (u64, u64, Instant)>>,
    /// Per check, the same for what its own threads touched.
    own: std::sync::Mutex<std::collections::HashMap<u64, (u64, u64, Instant)>>,
}

impl FakeEngine {
    pub fn with_fingerprints() -> FakeEngine {
        FakeEngine { fingerprints: true, ..FakeEngine::default() }
    }

    /// One whose `sleep MS` returns at once.
    pub fn quick() -> FakeEngine {
        FakeEngine { no_sleep: AtomicBool::new(true), ..FakeEngine::default() }
    }

    /// What the threads of every scripted check still running have touched (`own=N`), as the server's
    /// `ThreadMemFn` gives it.
    pub fn thread_memory(&self) -> Option<Vec<(u64, u64)>> {
        if self.threads_hidden.load(SeqCst) {
            return None;
        }
        let own = self.own.lock().unwrap();
        Some(own.iter().map(|(id, (b, r, t))| (*id, b + r * t.elapsed().as_millis() as u64)).collect())
    }

    /// What the threads of the scripted checks still running hold together.
    pub fn own_total(&self) -> u64 {
        self.thread_memory().unwrap_or_default().iter().map(|(_, b)| b).sum()
    }

    /// How many checks have reported memory (`mem=N`) so far.
    pub fn memory_reports(&self) -> usize {
        self.memory.lock().unwrap().len()
    }
}

struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        if !thread::panicking() {
            panic!("the panic payload panicked when dropped");
        }
    }
}

struct Active<'a>(&'a FakeEngine);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, SeqCst);
    }
}

impl FakeEngine {
    pub fn output(file_name: &str, contents: &str) -> String {
        format!("{file_name}:1:0: info: checked {} bytes\n", contents.len())
    }

    /// The output of `big N`: N bytes of numbered lines.
    pub fn big_output(n: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(n as usize);
        big_output_into(0, n, |b| out.extend_from_slice(b));
        out
    }
}

/// The bytes `from..to` of `FakeEngine::big_output`, in pieces: lines `w: info: line NNNNNNNNNN\n` of
/// 25 bytes each.
pub fn big_output_into(from: u64, to: u64, mut f: impl FnMut(&[u8])) {
    const LINE: u64 = 25;
    let mut at = from;
    let mut buf = Vec::with_capacity(1 << 20);
    while at < to {
        let i = at / LINE;
        let line = format!("w: info: line {i:010}\n");
        let skip = (at - i * LINE) as usize;
        let take = (LINE as usize - skip).min((to - at) as usize);
        buf.extend_from_slice(&line.as_bytes()[skip..skip + take]);
        at += take as u64;
        if buf.len() >= 1 << 20 {
            f(&buf);
            buf.clear();
        }
    }
    f(&buf);
}

impl Engine for FakeEngine {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.run(req, cancel, false)
    }

    fn check_isolated(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.isolated_calls.fetch_add(1, SeqCst);
        self.run(req, cancel, true)
    }

    fn kill(&self, _id: u64) {
        self.kills.fetch_add(1, SeqCst);
    }

    fn dependency_fingerprint(&self, req: &CheckRequest) -> Option<String> {
        if !self.fingerprints {
            return None;
        }
        let roots = req.env_var("LEAN_PATH").unwrap_or("");
        let parts: Vec<String> = roots
            .split(':')
            .filter(|r| !r.is_empty())
            .map(|r| fs::read_to_string(Path::new(&req.cwd).join(r).join("content")).unwrap_or_else(|_| "-".into()))
            .collect();
        Some(parts.join("|"))
    }

    fn check_memory(&self, id: u64) -> Option<u64> {
        if self.memory_hidden.load(SeqCst) {
            return None;
        }
        let (mem, rate, since) = self.memory.lock().unwrap().get(&id).copied()?;
        Some(mem + rate * since.elapsed().as_millis() as u64)
    }

    fn external_memory(&self) -> u64 {
        self.external.load(SeqCst)
    }

    fn release_memory(&self) {
        self.releases.fetch_add(1, SeqCst);
    }

    fn pause_store_writes(&self, paused: bool) {
        self.store_paused.store(if paused { 1 } else { 2 }, SeqCst);
    }

    fn status_json(&self) -> Option<String> {
        let queued = self.index_sets_queued.load(SeqCst);
        let refusals: Vec<u64> = self.refusals.iter().map(|n| n.load(SeqCst)).collect();
        Some(format!(
            "{{\"kills\":{},\"index_sets_queued\":{queued},\"index_sets_building\":0,\"stop_refusals_by_reason\":{refusals:?}}}",
            self.kills.load(SeqCst)
        ))
    }
}

type OwnMap = std::sync::Mutex<std::collections::HashMap<u64, (u64, u64, Instant)>>;

struct OwnEnds<'a>(Option<(&'a OwnMap, u64)>);

impl Drop for OwnEnds<'_> {
    fn drop(&mut self) {
        if let Some((m, id)) = self.0 {
            m.lock().unwrap().remove(&id);
        }
    }
}

impl FakeEngine {
    fn run(&self, req: &CheckRequest, cancel: &CancelToken, isolated: bool) -> CheckResponse {
        self.calls.fetch_add(1, SeqCst);
        let now = self.active.fetch_add(1, SeqCst) + 1;
        self.max_active.fetch_max(now, SeqCst);
        let _active = Active(self);
        // However it ends, its threads are done: what they touched is no longer theirs.
        let mut ended = OwnEnds(None);
        let text = String::from_utf8_lossy(&req.contents).into_owned();
        let lean_path = req.env_var("LEAN_PATH").unwrap_or("").to_string();
        self.seen.lock().unwrap().push([req.file_name.clone(), text.clone(), req.cwd.clone(), lean_path]);
        self.seen_ids.lock().unwrap().push(req.id);
        let mut script = text.lines().next().unwrap_or("").to_string();
        if req.file_name == leanfastd::warm::FILE_NAME {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(self.warm_ms.load(SeqCst)) && !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(2));
            }
            script = text.lines().last().and_then(|l| l.strip_prefix("import ")).unwrap_or("").replace('.', " ");
        }
        let first = script.as_str();
        let mut words = first.split_whitespace();
        let figure = |name: &str| first.split_whitespace().find_map(|w| w.strip_prefix(name)?.parse::<u64>().ok());
        if let Some(mem) = figure("mem=") {
            self.memory.lock().unwrap().insert(req.id, (mem, figure("grow=").unwrap_or(0), Instant::now()));
        }
        if let Some(own) = figure("own=") {
            self.own.lock().unwrap().insert(req.id, (own, figure("owngrow=").unwrap_or(0), Instant::now()));
            ended.0 = Some((&self.own, req.id));
        }
        let mut exit_code = 0;
        match (words.next(), words.next().and_then(|w| w.parse::<u64>().ok())) {
            (Some("sleep"), Some(_)) if self.no_sleep.load(SeqCst) => {}
            (Some("sleep"), Some(ms)) => {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(ms) {
                    if cancel.is_cancelled() {
                        self.cancels_seen.fetch_add(1, SeqCst);
                        return CheckResponse::decline("cancelled");
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            (Some("hang"), Some(ms)) => thread::sleep(Duration::from_millis(ms)),
            // in its header pass for MS (ignoring cancellation), then hangs as long again
            (Some("headerhang"), Some(ms)) => {
                let entry = lf_core::threadmem::header_pass_begin(req.id);
                thread::sleep(Duration::from_millis(ms));
                lf_core::threadmem::header_pass_end(entry);
                thread::sleep(Duration::from_millis(ms));
            }
            (Some("futexwait"), Some(ms)) => {
                lf_core::threadmem::begin_check(req.id);
                let before = lf_core::threadmem::switch(req.id);
                let (lock, never) = (std::sync::Mutex::new(()), std::sync::Condvar::new());
                let mut g = lock.lock().unwrap();
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(ms) && !cancel.is_cancelled() {
                    g = never.wait_timeout(g, Duration::from_millis(500)).unwrap().0;
                }
                drop(g);
                lf_core::threadmem::switch(before);
                lf_core::threadmem::end_check(req.id);
                if cancel.is_cancelled() {
                    self.cancels_seen.fetch_add(1, SeqCst);
                    return CheckResponse::decline("cancelled");
                }
            }
            (Some("taggedhang"), Some(ms)) => {
                lf_core::threadmem::begin_check(req.id);
                let before = lf_core::threadmem::switch(req.id);
                thread::sleep(Duration::from_millis(ms));
                lf_core::threadmem::switch(before);
                lf_core::threadmem::end_check(req.id);
            }
            (Some("panic"), _) => panic!("scripted panic"),
            (Some("flakypanic"), _) if !isolated => panic!("scripted panic"),
            (Some("flaky"), _) if !isolated => return CheckResponse::decline("flaky"),
            (Some("die"), _) => std::panic::panic_any(Bomb),
            (Some("decline"), _) => {
                let why = first.strip_prefix("decline ").unwrap_or("scripted");
                return CheckResponse::decline(why);
            }
            (Some("exit"), Some(n)) => exit_code = n as i32,
            (Some("printpath"), ms) => {
                thread::sleep(Duration::from_millis(ms.unwrap_or(0)));
                return CheckResponse {
                    stdout: format!("search path: {}\n", req.env_var("LEAN_PATH").unwrap_or("")).into_bytes(),
                    exit_code: 1,
                    stats_json: String::new(),
                    fallback: false,
                };
            }
            (Some("big"), Some(n)) => {
                return CheckResponse { stdout: FakeEngine::big_output(n), exit_code: 1, stats_json: String::new(), fallback: false };
            }
            (Some("rewrite"), _) => {
                fs::write(first.strip_prefix("rewrite ").unwrap(), "rewritten").unwrap();
            }
            _ => {}
        }
        // As the embedded engine: its figures at the end of the check.
        let at_end = |m: &std::sync::Mutex<std::collections::HashMap<u64, (u64, u64, Instant)>>| {
            m.lock().unwrap().get(&req.id).map(|(b, r, t)| b + r * t.elapsed().as_millis() as u64)
        };
        let mut stats = String::from("{\"fake\":true");
        if let Some(m) = at_end(&self.memory) {
            stats += &format!(",\"memEndBytes\":{m}");
        }
        if let Some(t) = at_end(&self.own) {
            stats += &format!(",\"threadMemBytes\":{t}");
        }
        stats.push('}');
        CheckResponse {
            stdout: FakeEngine::output(&req.file_name, &text).into_bytes(),
            exit_code,
            stats_json: stats,
            fallback: false,
        }
    }
}

/// Makes a file look last modified and last read `age` ago.
pub fn backdate(path: &Path, age: Duration) {
    let f = fs::File::options().write(true).open(path).unwrap();
    let t = std::time::SystemTime::now() - age;
    f.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t)).unwrap();
}

/// The files of the result cache, as paths.
pub fn objects(store: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for l1 in fs::read_dir(store.join("objects")).unwrap().flatten() {
        for l2 in fs::read_dir(l1.path()).unwrap().flatten() {
            out.extend(fs::read_dir(l2.path()).unwrap().flatten().map(|e| e.path()));
        }
    }
    out.sort();
    out
}

/// One of the engine's files under `STORE/commands`, last modified `age` ago.
pub fn command_file(store: &Path, name: &str, age: Duration) -> PathBuf {
    let p = store.join("commands").join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, b"{\"stored\":true}").unwrap();
    backdate(&p, age);
    p
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}
