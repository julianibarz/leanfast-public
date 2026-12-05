//! The engines that ship with the server.
//!
//! - [`StockEngine`] runs the stock `lean` binary once per check: the reference, and what a result cache
//!   in front of stock Lean needs.
//! - [`PipeEngine`] drives `lfengine serve STORE` child processes over pipes, so the Lean check engine
//!   can be exercised through the whole server before it is embedded.

use crate::proc;
use lf_core::json::Json;
use lf_core::platform;
use lf_core::sync::Stack;
use lf_core::{CancelToken, CheckRequest, CheckResponse, Engine};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Instant;

/// The child processes an engine has running, readable from any thread without a lock, so that the
/// memory watchdog can see what a check costs while the check's own thread is busy with the child.
struct Children {
    slots: Vec<ChildSlot>,
}

struct ChildSlot {
    /// 0: free. `CLAIMED`: being filled. Otherwise the child's process id.
    pid: AtomicU32,
    /// The check the child is working for; 0 when it is idle.
    check: AtomicU64,
}

const CLAIMED: u32 = u32::MAX;

impl Children {
    /// More children than this at once are not tracked: their memory goes uncounted.
    const SLOTS: usize = 128;

    fn new() -> Self {
        Children { slots: (0..Self::SLOTS).map(|_| ChildSlot { pid: AtomicU32::new(0), check: AtomicU64::new(0) }).collect() }
    }

    fn add(&self, pid: u32, check: u64) -> Option<usize> {
        let i = self.slots.iter().position(|s| s.pid.compare_exchange(0, CLAIMED, SeqCst, SeqCst).is_ok())?;
        self.slots[i].check.store(check, SeqCst);
        self.slots[i].pid.store(pid, SeqCst);
        Some(i)
    }

    fn set_check(&self, slot: Option<usize>, check: u64) {
        if let Some(i) = slot {
            self.slots[i].check.store(check, SeqCst);
        }
    }

    /// Call before the child is reaped where possible: a reaped child's process id can be reused, and
    /// a figure read through a stale slot would then describe some other process.
    fn remove(&self, slot: Option<usize>) {
        if let Some(i) = slot {
            self.slots[i].check.store(0, SeqCst);
            self.slots[i].pid.store(0, SeqCst);
        }
    }

    fn pids(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.slots.iter().filter_map(|s| {
            let pid = s.pid.load(SeqCst);
            (pid != 0 && pid != CLAIMED).then(|| (pid, s.check.load(SeqCst)))
        })
    }

    fn memory_of(&self, check: u64) -> Option<u64> {
        let (pid, _) = self.pids().find(|(_, c)| *c == check)?;
        platform::process_footprint_bytes(pid)
    }

    fn total_memory(&self) -> u64 {
        self.pids().filter_map(|(pid, _)| platform::process_footprint_bytes(pid)).sum()
    }
}

pub struct StockEngine {
    lean: PathBuf,
    threads: Option<usize>,
    children: Children,
}

impl StockEngine {
    pub fn new(lean: impl Into<PathBuf>) -> Self {
        StockEngine { lean: lean.into(), threads: None, children: Children::new() }
    }

    /// Gives each stock process this many threads (`LEAN_NUM_THREADS`) instead of the client's setting,
    /// so that the server's concurrency times this stays within its thread budget.
    pub fn threads_per_check(mut self, threads: Option<usize>) -> Self {
        self.threads = threads;
        self
    }
}

fn same_on_disk(path: &Path, contents: &[u8]) -> bool {
    fs::read(path).map(|b| b == contents).unwrap_or(false)
}

impl Engine for StockEngine {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        let t0 = Instant::now();
        // Stock reads the file itself. Answer only if it reads the bytes the client sent; otherwise the
        // result would be stored under the wrong identity.
        let path = Path::new(&req.cwd).join(&req.file_name);
        if !same_on_disk(&path, &req.contents) {
            return CheckResponse::decline("the file on disk differs from the request");
        }
        let mut cmd = Command::new(&self.lean);
        cmd.arg(&req.file_name).current_dir(&req.cwd);
        proc::apply_client_env(&mut cmd, &req.env);
        if let Some(n) = self.threads {
            cmd.env("LEAN_NUM_THREADS", n.to_string());
        }
        let mut slot = None;
        let done = proc::run_watched(&mut cmd, Some(cancel), None, &mut |pid| slot = self.children.add(pid, req.id));
        self.children.remove(slot);
        let done = match done {
            Ok(d) => d,
            Err(e) => return CheckResponse::decline(&format!("cannot run stock lean: {e}")),
        };
        if done.killed {
            return CheckResponse::decline("cancelled");
        }
        if !same_on_disk(&path, &req.contents) {
            return CheckResponse::decline("the file changed during the check");
        }
        // The protocol carries stdout and the exit code only; stderr output is declined.
        let Some(code) = done.status.code() else {
            return CheckResponse::decline("stock lean was killed by a signal");
        };
        if !done.stderr.is_empty() {
            return CheckResponse::decline("stock lean wrote to stderr");
        }
        let stats = Json::obj().with("engine", "stock").with("wall_ms", (t0.elapsed().as_secs_f64() * 1000.0).round());
        CheckResponse { stdout: done.stdout, exit_code: code, stats_json: stats.to_string(), fallback: false }
    }

    fn check_memory(&self, id: u64) -> Option<u64> {
        self.children.memory_of(id)
    }

    fn external_memory(&self) -> u64 {
        self.children.total_memory()
    }
}

struct PipeChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    cwd: String,
    env: Vec<(String, String)>,
    slot: Option<usize>,
}

/// Reply lines of `lfengine serve` start with this; other lines were printed by the checked file.
const REPLY_MARK: &[u8] = b"\x1eLF ";

const ACTIVE: u8 = 0;
const FINISHED: u8 = 1;
const KILLING: u8 = 2;
const KILLED: u8 = 3;

pub struct PipeEngine {
    command: Vec<String>,
    sysroot: Option<String>,
    scratch: PathBuf,
    /// Idle children. A check takes the whole list, keeps one and puts the others back, so no child is
    /// ever shared and nothing is locked.
    idle: Stack<PipeChild>,
    /// Children alive, idle or busy; kept at or below `max_children` when a check hands its child back.
    live: AtomicUsize,
    max_children: usize,
    threads: Option<usize>,
    seq: AtomicU64,
    children: Children,
    /// Killed by `release_memory`, not yet reaped.
    dead: Stack<PipeChild>,
}

impl PipeEngine {
    /// `command`: `[".../lfengine", "serve", STORE]`. `scratch`: where request files are written.
    /// `max_children`: how many engine processes to keep (the server's concurrency).
    pub fn new(
        command: Vec<String>,
        sysroot: Option<String>,
        scratch: impl Into<PathBuf>,
        max_children: usize,
    ) -> std::io::Result<Self> {
        let scratch = scratch.into();
        fs::create_dir_all(&scratch)?;
        if command.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "pipe engine: empty command"));
        }
        Ok(PipeEngine {
            command,
            sysroot,
            scratch,
            idle: Stack::new(),
            live: AtomicUsize::new(0),
            max_children: max_children.max(1),
            threads: None,
            seq: AtomicU64::new(0),
            children: Children::new(),
            dead: Stack::new(),
        })
    }

    /// See [`StockEngine::threads_per_check`].
    pub fn threads_per_check(mut self, threads: Option<usize>) -> Self {
        self.threads = threads;
        self
    }

    fn take_child(&self, req: &CheckRequest) -> std::io::Result<PipeChild> {
        self.reap();
        let mut all = VecDeque::new();
        self.idle.take_all(&mut all);
        // A child's search path is fixed when it starts, so it only serves requests with the same
        // working directory and environment.
        let mine = all.iter().position(|c| c.cwd == req.cwd && c.env == req.env).and_then(|i| all.remove(i));
        if mine.is_none() && self.live.load(SeqCst) >= self.max_children {
            // Make room: the oldest idle child was started for an environment nobody is using now.
            if let Some(stale) = all.pop_front() {
                self.discard(stale);
            }
        }
        for c in all {
            self.idle.push(c);
        }
        if let Some(c) = mine {
            return Ok(c);
        }
        let mut cmd = Command::new(&self.command[0]);
        cmd.args(&self.command[1..]).current_dir(&req.cwd);
        proc::apply_client_env(&mut cmd, &req.env);
        if let Some(s) = &self.sysroot {
            cmd.env("LEANFAST_SYSROOT", s);
        }
        if let Some(n) = self.threads {
            cmd.env("LEAN_NUM_THREADS", n.to_string());
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        self.live.fetch_add(1, SeqCst);
        let slot = self.children.add(child.id(), 0);
        Ok(PipeChild { child, stdin, stdout, cwd: req.cwd.clone(), env: req.env.clone(), slot })
    }

    fn exchange(&self, c: &mut PipeChild, req: &CheckRequest, file: &Path) -> Result<CheckResponse, String> {
        let line = Json::obj().with("file", file.to_string_lossy().as_ref()).with("name", req.file_name.as_str());
        c.stdin.write_all(format!("{line}\n").as_bytes()).and_then(|_| c.stdin.flush()).map_err(|e| e.to_string())?;
        let mut leaked = 0usize;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = c.stdout.read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the engine process ended".into());
            }
            if !buf.starts_with(REPLY_MARK) {
                leaked += n;
                continue;
            }
            let text = std::str::from_utf8(&buf[REPLY_MARK.len()..]).map_err(|_| "reply is not UTF-8")?;
            let j = Json::parse(text.trim_end()).map_err(|e| format!("bad reply: {e}"))?;
            let out = j.get("out").and_then(Json::as_str).ok_or("reply without \"out\"")?;
            let code = j.get("code").and_then(Json::as_i64).ok_or("reply without \"code\"")?;
            let stats = j.get("stats").map(|s| s.to_string()).unwrap_or_default();
            if leaked > 0 {
                // The file printed straight to the process's stdout; where stock would interleave that
                // with the messages is unknown here.
                return Ok(CheckResponse::decline("the checked file wrote to stdout directly"));
            }
            return Ok(CheckResponse { stdout: out.as_bytes().to_vec(), exit_code: code as i32, stats_json: stats, fallback: false });
        }
    }
}

impl PipeEngine {
    fn discard(&self, mut c: PipeChild) {
        let _ = c.child.kill();
        self.children.remove(c.slot);
        let _ = c.child.wait();
        self.live.fetch_sub(1, SeqCst);
    }

    fn reap(&self) {
        let mut dead = VecDeque::new();
        self.dead.take_all(&mut dead);
        for mut c in dead {
            let _ = c.child.wait();
        }
    }

    /// Two checks that start at the same moment can both find the idle list empty and both spawn, so
    /// the surplus is trimmed here.
    fn give_back(&self, c: PipeChild) {
        if self.live.load(SeqCst) > self.max_children {
            self.discard(c);
        } else {
            self.idle.push(c);
        }
    }
}

impl Engine for PipeEngine {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        if req.main_module.is_some() {
            // `lfengine serve` has no way to receive a module name and always uses `_stdin`.
            return CheckResponse::decline("the pipe engine cannot set the main module name");
        }
        let mut c = match self.take_child(req) {
            Ok(c) => c,
            Err(e) => return CheckResponse::decline(&format!("cannot start the engine process: {e}")),
        };
        let n = self.seq.fetch_add(1, SeqCst);
        let file = self.scratch.join(format!("{}-{}-{}.lean", std::process::id(), req.id, n));
        if let Err(e) = fs::write(&file, &req.contents) {
            self.give_back(c);
            return CheckResponse::decline(&format!("cannot write the request file: {e}"));
        }

        // `serve` has no cancel message, so a cancel kills the child. The state word makes sure the kill
        // can only hit this child while this check still owns it (its pid cannot be reused before we
        // reap it, and we reap only after the callback is known to be finished or disarmed).
        let state = Arc::new(AtomicU8::new(ACTIVE));
        let pid = c.child.id() as libc::pid_t;
        let st = state.clone();
        cancel.on_cancel(move || {
            if st.compare_exchange(ACTIVE, KILLING, SeqCst, SeqCst).is_ok() {
                // SAFETY: plain system call; see above for why `pid` is still our child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                st.store(KILLED, SeqCst);
            }
        });

        self.children.set_check(c.slot, req.id);
        let result = self.exchange(&mut c, req, &file);
        self.children.set_check(c.slot, 0);
        let _ = fs::remove_file(&file);
        let disarmed = state.compare_exchange(ACTIVE, FINISHED, SeqCst, SeqCst).is_ok();
        if !disarmed {
            while state.load(SeqCst) != KILLED {
                std::thread::yield_now();
            }
        }
        match result {
            Ok(resp) if disarmed => {
                self.give_back(c);
                resp
            }
            other => {
                self.discard(c);
                match other {
                    Err(e) if disarmed => CheckResponse::decline(&e),
                    _ => CheckResponse::decline("cancelled"),
                }
            }
        }
    }

    fn check_memory(&self, id: u64) -> Option<u64> {
        self.children.memory_of(id)
    }

    /// Idle engine processes keep their state in memory, so they count too.
    fn external_memory(&self) -> u64 {
        self.children.total_memory()
    }

    /// Ends the idle engine processes; the next check starts a fresh one.
    fn release_memory(&self) {
        let mut idle = VecDeque::new();
        self.idle.take_all(&mut idle);
        for mut c in idle {
            // The kill does not wait. Reaping a large process can take a while, so that is left to the
            // next check thread that comes by.
            let _ = c.child.kill();
            self.children.remove(c.slot);
            self.live.fetch_sub(1, SeqCst);
            self.dead.push(c);
        }
    }
}

impl Drop for PipeEngine {
    fn drop(&mut self) {
        self.reap();
        let mut all = VecDeque::new();
        self.idle.take_all(&mut all);
        for mut c in all {
            let _ = c.child.kill();
            let _ = c.child.wait();
        }
    }
}
