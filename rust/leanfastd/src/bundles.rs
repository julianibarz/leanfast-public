//! The server's bug bundles (`lf_core::bugs`): at most one per file per server life, the file's later
//! reasons noted in it. One thread writes them all (`lf-bugs`, started with the server when `bug_dir` is
//! set), so two of the same bytes never race. A request thread hands it its bundle and waits for the line
//! that names it before it answers; what the scheduler finds (a check it gave up on, the checks in flight
//! when the watchdog ended the server before) is handed over without waiting, so that the scheduler
//! never waits for the disk. `bug_max_per_hour` still holds.

use lf_core::bugs::{self, Filed, Limits, Report};
use lf_core::config::Config;
use lf_core::identity::Key;
use lf_core::platform;
use lf_core::sync::{Inbox, Reply};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bundles handed over without waiting that may wait to be written; more are dropped, with a log line.
const QUEUE: usize = 64;
/// How long a request thread waits for its line.
const REQUEST_WAIT: Duration = Duration::from_secs(5);

/// What one bundle holds besides the server's own facts.
#[derive(Default)]
pub(crate) struct Job {
    /// `lf_core::bugs::Report::kind`.
    pub kind: &'static str,
    pub file: String,
    pub contents: Option<Vec<u8>>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub lean_path: Option<String>,
    pub exit_code: i32,
    pub reason: String,
    pub request_id: Option<u64>,
    pub check_id: Option<u64>,
    pub extra: Vec<(&'static str, String)>,
    /// The log lines that contain any of these go into the bundle.
    pub about: Vec<String>,
    pub attach: Option<PathBuf>,
    /// Wait this long for a request's bundle of the same file, so that this one is a note in it.
    pub after_request: Option<Duration>,
    /// An answer from the quarantine: a file with a bundle already gets just its line, no note.
    pub quarantine_hit: bool,
}

impl Job {
    /// One bundle per file: by its bytes, or by its name when they are not at hand.
    fn key(&self) -> String {
        match &self.contents {
            Some(c) => Key::of_contents(c).hex(),
            None => format!("name:{}", self.file),
        }
    }
}

type Waiter = Option<Arc<Reply<String>>>;

enum Msg {
    /// A request thread waits for the line on the reply.
    File(Box<Job>, Waiter),
    /// The server is gone: write what is held and end.
    Stop,
}

struct Facts {
    dir: PathBuf,
    limits: Limits,
    toolchain_id: String,
    deps_fingerprint: String,
}

pub(crate) struct Bundles {
    inbox: Option<Arc<Inbox<Msg>>>,
    /// Handed over without waiting and not written yet.
    queued: Arc<AtomicUsize>,
    dropped: AtomicU64,
}

fn log(msg: &str) {
    platform::write_stderr(&format!("{} leanfastd: {msg}\n", platform::rfc3339(platform::now_ms())));
}

/// Writes one bundle, or notes the job in the one there is (`lf_core::bugs::file` writes a `seen-` file).
fn write(facts: &Facts, filed: &mut HashMap<String, String>, job: &Job) -> String {
    let key = job.key();
    if job.quarantine_hit {
        if let Some(line) = filed.get(&key) {
            return line.clone();
        }
    }
    let report = Report {
        origin: "server",
        kind: job.kind,
        file: &job.file,
        contents: job.contents.as_deref(),
        argv: &job.argv,
        cwd: &job.cwd,
        lean_path: job.lean_path.as_deref(),
        toolchain_id: &facts.toolchain_id,
        deps_fingerprint: &facts.deps_fingerprint,
        exit_code: job.exit_code,
        reason: &job.reason,
        request_id: job.request_id,
        check_id: job.check_id,
        log: Some(bugs::log_about(&job.about)),
        attach: job.attach.as_deref(),
        extra: &job.extra.iter().map(|(n, t)| (*n, t.clone())).collect::<Vec<_>>(),
    };
    let line = match bugs::file(&facts.dir, &facts.limits, &report) {
        Ok(f @ (Filed::New { .. } | Filed::Again { .. })) => {
            let line = f.line();
            filed.insert(key, line.clone());
            line
        }
        // Over the hourly limit: a later one of this file may still be filed.
        Ok(f) => f.line(),
        Err(e) => format!("bug not filed: {e}"),
    };
    let what = match (job.request_id, job.check_id) {
        (Some(r), _) => format!("request {r}"),
        (None, Some(c)) => format!("check {c} ({})", job.file),
        (None, None) => job.file.clone(),
    };
    log(&format!("{what}: {line}"));
    line
}

/// The filing thread: writes what it is handed, in order, but holds a job that waits for a request's
/// bundle until that bundle is written or its wait is over.
fn run(facts: Facts, inbox: Arc<Inbox<Msg>>, queued: Arc<AtomicUsize>) {
    let mut filed = HashMap::new();
    let mut held: Vec<(Instant, Box<Job>, Waiter)> = Vec::new();
    let mut batch = VecDeque::new();
    let mut stopping = false;
    loop {
        inbox.drain(&mut batch);
        for m in batch.drain(..) {
            match m {
                Msg::Stop => stopping = true,
                Msg::File(job, reply) => match job.after_request {
                    Some(wait) if !filed.contains_key(&job.key()) => held.push((Instant::now() + wait, job, reply)),
                    _ => deliver(&facts, &mut filed, &queued, &job, reply),
                },
            }
        }
        let now = Instant::now();
        let (due, wait): (Vec<_>, Vec<_>) =
            held.drain(..).partition(|(t, job, _)| stopping || *t <= now || filed.contains_key(&job.key()));
        held = wait;
        for (_, job, reply) in due {
            deliver(&facts, &mut filed, &queued, &job, reply);
        }
        if stopping {
            return;
        }
        let next = held.iter().map(|(t, _, _)| t.saturating_duration_since(now)).min();
        inbox.park(Some(next.unwrap_or(Duration::from_secs(60))));
    }
}

fn deliver(facts: &Facts, filed: &mut HashMap<String, String>, queued: &AtomicUsize, job: &Job, reply: Waiter) {
    let line = write(facts, filed, job);
    match reply {
        Some(r) => r.fill(line),
        None => {
            queued.fetch_sub(1, Relaxed);
        }
    }
}

impl Bundles {
    pub fn new(cfg: &Config) -> Bundles {
        let queued = Arc::new(AtomicUsize::new(0));
        let inbox = cfg.bug_dir.as_ref().and_then(|dir| {
            let facts = Facts {
                dir: dir.clone(),
                limits: Limits::of(cfg),
                toolchain_id: cfg.toolchain_id.clone(),
                deps_fingerprint: cfg.deps_fingerprint.clone(),
            };
            let inbox = Arc::new(Inbox::new());
            let (i, q) = (inbox.clone(), queued.clone());
            match std::thread::Builder::new().name("lf-bugs".into()).spawn(move || run(facts, i, q)) {
                Ok(_) => Some(inbox),
                Err(e) => {
                    log(&format!("no bug bundles: no thread to file them: {e}"));
                    None
                }
            }
        });
        Bundles { inbox, queued, dropped: AtomicU64::new(0) }
    }

    pub fn enabled(&self) -> bool {
        self.inbox.is_some()
    }

    /// Files the bundle (a request thread, before its answer) and returns the line that says where it
    /// is, or that it is being filed when the filing thread is slow.
    pub fn file_now(&self, job: Job) -> Option<String> {
        let inbox = self.inbox.as_ref()?;
        let reply = Arc::new(Reply::new());
        inbox.push(Msg::File(Box::new(job), Some(reply.clone())));
        Some(reply.wait(Some(REQUEST_WAIT)).cloned().unwrap_or_else(|| "bug being filed (the server's log names it)".into()))
    }

    /// Hands the bundle to the filing thread; never waits.
    pub fn file_later(&self, job: Job) {
        let Some(inbox) = &self.inbox else { return };
        if self.queued.fetch_add(1, Relaxed) >= QUEUE {
            self.queued.fetch_sub(1, Relaxed);
            if self.dropped.fetch_add(1, Relaxed) == 0 {
                log(&format!("bug not filed for {}: {QUEUE} bundles wait to be written already", job.file));
            }
            return;
        }
        inbox.push(Msg::File(Box::new(job), None));
    }
}

impl Drop for Bundles {
    /// The filing thread writes what it holds and ends.
    fn drop(&mut self) {
        if let Some(inbox) = &self.inbox {
            inbox.push(Msg::Stop);
        }
    }
}
