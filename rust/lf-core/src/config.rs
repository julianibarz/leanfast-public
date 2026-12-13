//! Configuration, read from one JSON file shared by the server and the client.
//! Full-line comments starting with `//` or `#` are allowed.

use crate::json::Json;
use std::path::{Path, PathBuf};

/// The answer to a check the memory policy cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryAnswer {
    /// The check runs again in the server once its cancelled attempt has ended, ahead of the queue;
    /// its client only waits. Stopped for memory a second time, it is answered "killed"
    /// (`memory_exit_code`) and quarantined.
    Retry,
    /// Every check cancelled for memory is answered "killed" and quarantined.
    Killed,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Unix socket the server listens on. (Path limit: 103 bytes on macOS.) Its directory is created
    /// with mode 0700 if it does not exist.
    pub socket: PathBuf,
    /// Permission bits of the socket file.
    pub socket_mode: u32,
    /// Spool directory for the file transport; `None` disables it.
    pub spool: Option<PathBuf>,
    /// Client: "auto" (socket, then spool when the socket cannot be used), "socket" or "spool".
    pub transport: String,
    /// Root of the SSD store (result cache, verdict log, audit records).
    pub store: PathBuf,
    /// The store (result cache and the engine's files together) never grows beyond this.
    pub store_cap_bytes: u64,
    /// The store always leaves this much free on its volume.
    pub store_floor_bytes: u64,
    /// Entries not used for this long are deleted. 0 disables the limit.
    pub store_max_age_ms: u64,
    /// The janitor never deletes one of the engine's files while it is younger than this: the engine
    /// writes a temporary file and renames it.
    pub store_min_age_ms: u64,
    /// Time between two routine walks of the engine's files.
    pub store_janitor_period_ms: u64,
    /// fsync entries before publishing them. Off: a torn entry after a crash fails its checksum and is
    /// treated as a miss.
    pub store_fsync: bool,
    /// Checks that may run at the same time.
    pub concurrency: usize,
    /// Requests that may wait for a check slot; beyond that the client is told to send the request again ("retry").
    pub max_queue: usize,
    /// CPU threads all checks together may use. The stock and pipe engines give each child process
    /// `thread_budget / concurrency` threads; an embedded engine sizes Lean's thread pool from it.
    /// 0: no limit.
    pub thread_budget: usize,
    /// Soft memory ceiling on the server's own footprint: above it no further check is started and the
    /// escalation begins (see `memory_drain_s`). 0 disables it.
    pub memory_soft_bytes: u64,
    /// Hard memory ceiling: above it the server drains at once, and the check whose own threads have
    /// touched the most memory is cancelled (none where the host does not count memory by thread).
    /// 0 disables it.
    pub memory_hard_bytes: u64,
    /// Escalation above the soft limit: the engine is asked to release memory; if the footprint is
    /// still above the limit after this long, the server drains and leaves for a fresh process.
    pub memory_release_wait_s: f64,
    /// What the client of a check cancelled at the hard limit is told (`memory_victim_answer`).
    pub memory_answer: MemoryAnswer,
    /// The shared lane's limit per check: a check whose own threads (`threadmem`) have touched this
    /// much while others run is stopped and runs again alone (the solo lane, `memory_solo_bytes`); with
    /// `memory_victim_answer` "killed" it is answered "killed" and quarantined at once. Does nothing where
    /// the host does not count memory by thread. `memory_check_gb`: a number, 0 for no limit, or
    /// "auto" (the default, `memory_check_auto`): the larger of min(0.4 x the machine's memory, 0.6 x
    /// the soft limit) and 0.6 x the machine's memory less the server's footprint with nothing running
    /// (36 GB on a 64 GB machine, not 24: rc9i lf-bench-3b, fa81dd9dc4ca needs some 33 GB, stock answers
    /// it, and the 24 GB cap cut it at 885 s).
    pub memory_check_bytes: u64,
    pub memory_check_auto: bool,
    /// The solo lane's limit: a check that runs alone (after it was stopped for memory twice, or over
    /// the shared lane's limit, or in flight at two memory exits of the server) whose own threads touch
    /// this much is answered 137 "killed: memory, N GB, culprit", quarantined and filed as a bug.
    /// `memory_solo_gb`: a number, 0 for no limit, or "auto" (the default, `memory_solo_auto`): the
    /// abort limit (else the hard limit) less the footprint of the server with nothing running.
    pub memory_solo_bytes: u64,
    pub memory_solo_auto: bool,
    /// No longer used (`memory_victim_min_gb` is still accepted): the victim of the process's memory
    /// has no floor. It is the check that takes the footprint to the abort limit first by its own
    /// sustained growth, size the tie-break (abortfix: in none of 8 memory exits of soaks rc9 and rc9b
    /// had the fastest-growing check been stopped).
    pub memory_victim_min_bytes: u64,
    /// The earlier escalation: still over the soft limit after `memory_release_wait_s` with no check
    /// over its own limit, or over the hard limit, the server drains and leaves. Off (the default): it
    /// stops admitting checks and stops the checks that grow (they run again in the server), one at a
    /// time and waiting for each one's memory to come back, also past a given-up thread that keeps its
    /// memory; it leaves only when nothing runs (`memory_idle_exit_s`, not while a given-up check's
    /// memory is still being reclaimed) or at the abort limit.
    pub memory_soft_drain: bool,
    /// A check cancelled for memory whose own figure still rises this long after the cancel is not
    /// given `cancel_grace_s`: it goes to `Engine::kill` at once. 0: every check gets the grace.
    /// Over the soft limit, or after more than 1 GB of real growth since the cancel, the first memory
    /// poll that sees it grow does so.
    pub memory_kill_wait_s: f64,
    /// The drain: when the cancelled check's thread was given up, or its end did not bring the
    /// footprint under the soft limit, or the hard limit is reached, no new check starts, the running
    /// ones get this long to finish, and the server leaves (status 75) for a fresh process; requests
    /// without an answer are sent again by their clients. 0: no escalation and no drain: the soft
    /// limit only holds admission (one check is always allowed) and above the hard limit one check
    /// is cancelled per `shed_cooldown_ms`.
    pub memory_drain_s: f64,
    /// Admission held for memory this long while requests wait, with the excess over the soft limit
    /// mostly (more than half) memory of given-up checks, which only a fresh process gets back: the
    /// server drains (`memory_drain_s`) and leaves; the checks still running go to the next server with
    /// their run time (`proto::RAN_ENV`). 0: requests wait until the running checks have finished.
    pub memory_held_restart_s: f64,
    /// Last resort: above this footprint the server leaves at once (status 75) so that its supervisor
    /// starts a fresh process; the clients of the checks in flight send their requests again. For a
    /// check that ignores its cancellation and keeps growing. 0 disables it.
    pub memory_abort_bytes: u64,
    /// Above the soft limit (the hard limit without the escalation) with no check running, the memory
    /// will not come back by itself: after this long the server leaves (status 75) for a fresh
    /// process, but not while a given-up check's memory is still being reclaimed, nor, under the hard
    /// limit, while requests wait (queued or requeued): they run here, one at a time. A request
    /// waiting at `MEMORY_KILL_STRIKES` (3) memory exits is answered "killed" for memory once. 0: it
    /// stays, and above the hard limit requests wait until the memory is given back.
    pub memory_idle_exit_s: f64,
    /// The limit for a server in which no check is running, where leaving costs no check: above it for
    /// `memory_idle_exit_s` with nothing running (nothing starts meanwhile), a server that has run a
    /// check leaves for a fresh process. It sheds what checks leave behind before the soft limit is
    /// reached. 0: off.
    pub memory_idle_restart_bytes: u64,
    pub memory_poll_ms: u64,
    /// Minimum time between two requests to the engine to release memory, and without the escalation
    /// between two memory cancellations, so that a cancelled check can release its memory.
    pub shed_cooldown_ms: u64,
    /// The machine's capacity file (JSON). Level "high": start nothing new (see `capacity_hold_high`).
    /// "critical": cancel every check. Anything else, or no file: no restriction.
    pub capacity_file: Option<PathBuf>,
    /// Whether level "high" holds new checks back (the default). Off where whoever calls the client
    /// already decides what may start at "high" (a job queue, a benchmark that holds a capacity
    /// grant): a second gate here only makes those checks wait in the server's queue while the same
    /// caller's stock Lean runs. "critical" cancels everything either way.
    pub capacity_hold_high: bool,
    /// The member of the capacity file that holds the level.
    pub capacity_key: String,
    /// The member of the capacity file that holds the disk level. Anything but "ok" (a missing member
    /// counts as "ok") stops writes to the result cache and brings the store down to half its size.
    pub capacity_disk_key: String,
    pub capacity_poll_ms: u64,
    /// Scheduling niceness the server gives itself (and so its engine threads and child processes).
    pub niceness: i32,
    /// The stock `lean` binary: the stock engine and the audit run it, and its toolchain's library is a
    /// static root. The client never runs it.
    pub stock_lean: PathBuf,
    /// Identifies the toolchain in the cache identity.
    pub toolchain_id: String,
    /// Generation id of the static roots: change it whenever the toolchain library or a package build
    /// directory changes.
    pub deps_fingerprint: String,
    /// `LEAN_PATH` roots whose contents only change together with `deps_fingerprint`. Patterns over
    /// absolute paths: `*` matches within one path component, `**` across components. The toolchain's
    /// own library directory (`<stock_lean>/../../lib/lean`) is always static.
    pub static_roots: Vec<String>,
    /// For a host program that fingerprints the other roots by the content of their files
    /// (`leanfastd::by_content`): false turns that off, and a request with such a root is not cached.
    pub deps_by_content: bool,
    /// For how long a file that was stopped for memory or time, or did not stop when cancelled, is
    /// answered "killed" at once when the same bytes are sent again (`STORE/quarantine.json`). 0: never.
    pub quarantine_hours: f64,
    /// Where answers that are not verdicts (no verdict 75, internal error 70) file a bug bundle
    /// (`lf_core::bugs`); None: nowhere.
    pub bug_dir: Option<PathBuf>,
    /// At most this many new bundles in any hour, and this many bytes in all; a bundle of bytes already
    /// filed is only counted.
    pub bug_max_per_hour: u64,
    pub bug_max_bytes: u64,
    /// A file that was running when a server crashed runs alone (nothing starts beside it) for at most
    /// this long; then other checks start beside it again. 0: no limit.
    pub crash_solo_s: f64,
    /// A running check whose threads wait in futexes while the whole process (but the scheduler's own
    /// thread) has used no processor time to speak of for this long (no header pass in progress, none of
    /// its threads in a system call other than a futex wait) is stalled: its stacks are written, it is
    /// answered with an internal error and the server drains and leaves for a fresh one. 0: off.
    pub stall_s: f64,
    /// How many of the headers that recent checks imported a server imports again right after its
    /// start, the most used first (`STORE/warm.json`). 0: none, and none are noted.
    pub warm_headers: usize,
    /// "stock" or "pipe"; a host program may add engines (the one-process server: "embedded").
    pub engine: String,
    /// Part of the cache identity; defaults to `engine`.
    pub engine_id: String,
    /// If set, requests from any other working directory are not served (exit 70, path "error").
    pub expected_cwd: Option<String>,
    /// If set, requests with any other `LEAN_PATH` are not served (an unset variable equals "").
    pub expected_lean_path: Option<String>,
    /// `LEAN*` variables that must have exactly this value, else the request is not served.
    pub env_expected: Vec<(String, String)>,
    /// `LEAN*` variables that do not influence the output: left out of the identity.
    pub env_ignored: Vec<String>,
    /// Per-check limit on engine time; the check is cancelled and answered with `timeout_exit_code`.
    pub timeout_s: f64,
    pub timeout_exit_code: i32,
    /// Exit code for a check cancelled through the kill API (`cancel ID`).
    pub cancel_exit_code: i32,
    /// Exit code for a check cancelled for memory or machine capacity (`shed`, a critical capacity
    /// level, and the memory policy where its victims are answered "killed").
    pub memory_exit_code: i32,
    /// How long a check cancelled for memory or capacity (or while the footprint is over the soft
    /// limit, or for a restart) may keep running before `Engine::kill` is called and its thread is
    /// given up.
    pub cancel_grace_s: f64,
    /// The same for a cancel without memory urgency (a timeout, its client left, `cancel ID`): a check
    /// that sees its cancel frees its memory; one stopped by force keeps it until a restart. Never
    /// shorter than `cancel_grace_s`.
    pub cancel_grace_no_memory_s: f64,
    /// More given-up threads than this and `status` reports the server as unhealthy.
    pub max_lost_workers: usize,
    /// Stack of a check thread. Stock Lean runs the frontend on the main thread (8 MB by default).
    pub check_stack_bytes: usize,
    /// Fraction of rejections (exit code 1) marked for re-checking with stock Lean.
    pub audit_fraction: f64,
    /// No submitted source text is kept anywhere on disk (a site that promised to keep only a file's
    /// hash, its verdict and its log). On: the result cache still maps a request's identity to its
    /// verdict and output; the engine keeps its command states and tactic results in memory only (no
    /// `STORE/commands`); a bug bundle carries the file's hash and name, not its bytes; no rejection is
    /// sampled for the stock audit (its record holds the file); the spool transport is off (its
    /// requests are files), the client only uses the socket; no core dumps (they hold the files in
    /// flight). The warm-up table keeps only import lines (`warm::header_of`), never anything else.
    pub no_retention: bool,
    /// With `no_retention`: true keeps the system's core-dump limit (a core holds the files in flight,
    /// so this breaks the promise while a core exists; for chasing a crash only). Default false.
    pub no_retention_keep_cores: bool,
    /// Server: false turns the result cache off: no answer is looked up in `STORE/objects` or written
    /// there; every request is checked. For a host where the code being checked could write the store
    /// (it runs as the server's user) and so plant a verdict for other bytes. Default true.
    pub result_cache: bool,
    /// Server: interval of "still working" frames. Client: drops the connection and sends the request
    /// again after `client_stall_ms` without any frame. 0 disables either side.
    pub heartbeat_ms: u64,
    pub client_stall_ms: u64,
    /// Client: while no server answers (none is there, it leaves for a fresh process, the connection
    /// breaks, it asks for the request again), the client sends the request again for this long, then
    /// exits with status 75 and no verdict (`client_wait_s`).
    pub client_wait_ms: u64,
    /// Further leanfast servers (sockets), in order: the client sends a request to the next one when
    /// the one before answered an internal error (70) or nothing within `failover_wait_ms`. Never stock.
    pub failover_sockets: Vec<PathBuf>,
    pub failover_wait_ms: u64,
    /// Pipe engine: command line (`[".../lfengine", "serve", STORE]`), its `LEANFAST_SYSROOT`.
    pub pipe_command: Vec<String>,
    pub pipe_sysroot: Option<String>,
    /// Watchdog of an engine that runs inside the server process (ignored by the engines that run
    /// Lean in other processes): time between two looks at the engine; 0 turns it off.
    pub watchdog_period_ms: u64,
    /// A probe of the engine's shared structures must answer within this time; so many failures in
    /// a row end the process with status 75.
    pub watchdog_probe_timeout_ms: u64,
    pub watchdog_probe_failures: u32,
    /// Longest time one check may hold the engine's import lock; 0: no limit.
    pub watchdog_import_ms: u64,
    /// So many check threads given up on and the process is replaced; 0: never for that reason.
    pub watchdog_abandoned_threads: u64,
    /// A canary check runs when no check has been running for this long (0: no canary) and must
    /// come back within `watchdog_canary_timeout_ms`.
    pub watchdog_canary_idle_ms: u64,
    pub watchdog_canary_timeout_ms: u64,
}

const GB: u64 = 1 << 30;

impl Default for Config {
    fn default() -> Self {
        Config {
            socket: PathBuf::from("/tmp/leanfast.sock"),
            socket_mode: 0o600,
            spool: None,
            transport: "auto".into(),
            store: PathBuf::from("/tmp/leanfast-store"),
            store_cap_bytes: 100 * GB,
            store_floor_bytes: 5 * GB,
            store_max_age_ms: 7 * 24 * 3600 * 1000,
            store_min_age_ms: 300 * 1000,
            store_janitor_period_ms: 600 * 1000,
            store_fsync: false,
            concurrency: 4,
            max_queue: 10_000,
            thread_budget: 5,
            memory_soft_bytes: 9 * GB,
            memory_hard_bytes: 12 * GB,
            memory_release_wait_s: 2.0,
            memory_answer: MemoryAnswer::Retry,
            memory_check_bytes: 0,
            memory_check_auto: true,
            memory_solo_bytes: 0,
            memory_solo_auto: true,
            memory_victim_min_bytes: GB,
            memory_soft_drain: false,
            memory_kill_wait_s: 0.25,
            memory_drain_s: 60.0,
            memory_held_restart_s: 120.0,
            memory_abort_bytes: 0,
            memory_idle_exit_s: 1.0,
            memory_idle_restart_bytes: 0,
            memory_poll_ms: 250,
            shed_cooldown_ms: 1000,
            capacity_file: None,
            capacity_hold_high: true,
            capacity_key: "level".into(),
            capacity_disk_key: "disk_level".into(),
            capacity_poll_ms: 1000,
            niceness: 10,
            stock_lean: PathBuf::from("lean"),
            toolchain_id: String::new(),
            deps_fingerprint: String::new(),
            static_roots: vec!["**/.lake/packages/*/.lake/build/lib/lean".into()],
            deps_by_content: true,
            quarantine_hours: 24.0,
            bug_dir: None,
            no_retention: false,
            no_retention_keep_cores: false,
            result_cache: true,
            bug_max_per_hour: 20,
            bug_max_bytes: 200 << 20,
            crash_solo_s: 30.0,
            stall_s: 30.0,
            warm_headers: 4,
            engine: "stock".into(),
            engine_id: String::new(),
            expected_cwd: None,
            expected_lean_path: None,
            env_expected: Vec::new(),
            env_ignored: vec!["LEAN_NUM_THREADS".into()],
            timeout_s: 1800.0,
            timeout_exit_code: 124,
            cancel_exit_code: 130,
            memory_exit_code: 137,
            cancel_grace_s: 10.0,
            cancel_grace_no_memory_s: 30.0,
            max_lost_workers: 2,
            check_stack_bytes: 8 << 20,
            audit_fraction: 0.05,
            heartbeat_ms: 1000,
            client_stall_ms: 15_000,
            client_wait_ms: 600_000,
            failover_sockets: Vec::new(),
            failover_wait_ms: 20_000,
            pipe_command: Vec::new(),
            pipe_sysroot: None,
            watchdog_period_ms: 5_000,
            watchdog_probe_timeout_ms: 1_000,
            watchdog_probe_failures: 3,
            watchdog_import_ms: 600_000,
            watchdog_abandoned_threads: 3,
            watchdog_canary_idle_ms: 300_000,
            watchdog_canary_timeout_ms: 60_000,
        }
    }
}

fn strip_comments(text: &str) -> String {
    text.lines()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("//") || t.starts_with('#') {
                ""
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Matches `text` against a pattern in which `*` stands for any run of characters other than '/' and
/// `**` for any run of characters.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some(b'*') => {
                let deep = p.get(1) == Some(&b'*');
                let rest = if deep { &p[2..] } else { &p[1..] };
                let mut i = 0;
                loop {
                    if go(rest, &t[i..]) {
                        return true;
                    }
                    if i == t.len() || (!deep && t[i] == b'/') {
                        return false;
                    }
                    i += 1;
                }
            }
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(pattern.as_bytes(), text.as_bytes())
}

/// A leading `~/` stands for the home directory.
fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if !home.is_empty() => format!("{}/{rest}", home.trim_end_matches('/')),
        _ => path.to_string(),
    }
}

fn strings(v: &Json, k: &str) -> Result<Vec<String>, String> {
    v.as_arr()
        .ok_or(format!("{k}: expected an array"))?
        .iter()
        .map(|x| x.as_str().map(str::to_string).ok_or(format!("{k}: expected strings")))
        .collect()
}

impl Config {
    /// The shared lane's limit per check (`memory_check_bytes`) on a machine with `ram` bytes (0:
    /// unknown), for a server whose footprint with nothing running is `image`. 0: none.
    pub fn check_limit(&self, ram: u64, image: u64) -> u64 {
        if !self.memory_check_auto {
            return self.memory_check_bytes;
        }
        let of_ram = if ram > 0 { (ram as f64 * 0.4) as u64 } else { u64::MAX };
        let of_soft = if self.memory_soft_bytes > 0 { (self.memory_soft_bytes as f64 * 0.6) as u64 } else { u64::MAX };
        // not over the soft limit, where admission is held
        let heavy = if ram > 0 { ((ram as f64 * 0.6) as u64).saturating_sub(image) } else { 0 };
        let heavy = if self.memory_soft_bytes > 0 { heavy.min(self.memory_soft_bytes) } else { heavy };
        match of_ram.min(of_soft) {
            u64::MAX => 0,
            b => b.max(heavy),
        }
    }

    /// The most the abort limit plus its margin may reach on a machine with `ram` bytes: its memory less
    /// max(3 GB, 5%) of headroom (rc9j, lf-bench-9: abort 56 GiB on a 62 GB VM, from MemTotal rounded up
    /// to 64; the footprint reached 59.4 GB and RSS 62.0 GB). 0: unknown.
    pub fn abort_cap(ram: u64) -> u64 {
        if ram == 0 { 0 } else { ram.saturating_sub((3u64 << 30).max(ram / 20)) }
    }

    /// The memory limits as fractions of the machine's memory (rc9k): a limit from the file is used only
    /// where it is lower (rc9j, lf-bench-3b: hard 48 and abort 56 GiB on every VM; on the one with 63.2
    /// GB the kernel killed the server at 58.3 GB anon RSS, short of the abort limit).
    pub const IDLE_OF_RAM: f64 = 0.45;
    pub const SOFT_OF_RAM: f64 = 0.60;
    pub const HARD_OF_RAM: f64 = 0.70;
    pub const ABORT_OF_RAM: f64 = 0.80;

    /// Past the abort limit, how far the footprint may go before the server leaves: at most 4 GiB and
    /// half of what the machine has over the abort limit, and (the machine's memory known) no more
    /// than keeps abort + margin within `abort_cap`.
    pub fn abort_margin_on(abort: u64, ram: u64) -> u64 {
        let m = (4u64 << 30).min(ram.saturating_sub(abort) / 2);
        match Config::abort_cap(ram) {
            0 => m,
            cap => m.min(cap.saturating_sub(abort)),
        }
    }

    /// Derives the memory limits from a machine with `ram` bytes (0: unknown, nothing changes): idle,
    /// soft, hard and abort are `*_OF_RAM` of it, or the file's value where that is lower (0 in the file:
    /// the fraction; the abort limit is always on; an idle limit of 0 stays off). Then the abort limit at most `abort_cap` less 1 GiB
    /// (the least margin), the hard limit under it, the soft limit under the hard one, the idle limit
    /// at most the soft one, 1 GiB apart each. What it changed and the effective values, for the log.
    pub fn clamp_to_machine(&mut self, ram: u64) -> Vec<String> {
        const GIB: u64 = 1 << 30;
        let cap = Config::abort_cap(ram);
        let mut out = Vec::new();
        if cap == 0 {
            return out;
        }
        // 0 for the idle limit is off, and stays off
        let mut clamp = |name: &str, v: &mut u64, top: u64, why: &str| {
            if (*v == 0 && name != "memory_idle_restart") || *v > top {
                if *v > 0 {
                    out.push(format!("{name} {} MB is lowered to {} MB ({why}; the machine has {} MB)", *v >> 20, top >> 20, ram >> 20));
                }
                *v = top;
            }
        };
        let of = |f: f64| (ram as f64 * f) as u64;
        clamp("memory_abort", &mut self.memory_abort_bytes, of(Config::ABORT_OF_RAM), "0.80 x its memory");
        clamp("memory_hard", &mut self.memory_hard_bytes, of(Config::HARD_OF_RAM), "0.70 x its memory");
        clamp("memory_soft", &mut self.memory_soft_bytes, of(Config::SOFT_OF_RAM), "0.60 x its memory");
        clamp("memory_idle_restart", &mut self.memory_idle_restart_bytes, of(Config::IDLE_OF_RAM), "0.45 x its memory");
        let room = format!("abort and its margin stay {} MB under it", (ram - cap) >> 20);
        clamp("memory_abort", &mut self.memory_abort_bytes, cap.saturating_sub(GIB), &room);
        let top = self.memory_abort_bytes.saturating_sub(GIB);
        clamp("memory_hard", &mut self.memory_hard_bytes, top, "1 GiB under the abort limit");
        let top = self.memory_hard_bytes.saturating_sub(GIB);
        clamp("memory_soft", &mut self.memory_soft_bytes, top, "1 GiB under the hard limit");
        let top = self.memory_soft_bytes;
        clamp("memory_idle_restart", &mut self.memory_idle_restart_bytes, top, "at most the soft limit");
        let margin = Config::abort_margin_on(self.memory_abort_bytes, ram);
        out.push(format!(
            "memory limits on this machine ({} MB): idle {} MB, soft {} MB, hard {} MB, abort {} MB + margin {} MB = {} MB (at most {} MB: its memory less max(3 GiB, 5%))",
            ram >> 20,
            self.memory_idle_restart_bytes >> 20,
            self.memory_soft_bytes >> 20,
            self.memory_hard_bytes >> 20,
            self.memory_abort_bytes >> 20,
            margin >> 20,
            (self.memory_abort_bytes + margin) >> 20,
            cap >> 20
        ));
        out
    }

    /// The solo lane's limit (`memory_solo_bytes`) for a server whose footprint with nothing running is
    /// `idle_base`. 0: none.
    pub fn solo_limit(&self, idle_base: u64) -> u64 {
        if !self.memory_solo_auto {
            return self.memory_solo_bytes;
        }
        let top = if self.memory_abort_bytes > 0 { self.memory_abort_bytes } else { self.memory_hard_bytes };
        if top == 0 { 0 } else { top.saturating_sub(idle_base).max(top / 2) }
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// For the client: a setting this binary does not know is skipped, because the file may have been
    /// written for a newer server.
    pub fn load_lenient(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::parse_with(&text, true).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        Config::parse_with(text, false)
    }

    fn parse_with(text: &str, skip_unknown: bool) -> Result<Config, String> {
        let j = Json::parse(&strip_comments(text))?;
        let mut c = Config::default();
        let Json::Obj(members) = &j else { return Err("the configuration must be a JSON object".into()) };
        for (k, v) in members {
            let s = || v.as_str().map(str::to_string).ok_or(format!("{k}: expected a string"));
            let path = || s().map(|p| PathBuf::from(expand_home(&p)));
            let paths = || strings(v, k).map(|l| l.iter().map(|p| expand_home(p)).collect::<Vec<_>>());
            let n = || v.as_f64().filter(|x| *x >= 0.0).ok_or(format!("{k}: expected a non-negative number"));
            let b = || v.as_bool().ok_or(format!("{k}: expected true or false"));
            let gb = || n().map(|x| (x * GB as f64) as u64);
            let gb_or_auto = || match v {
                Json::Str(t) if t == "auto" => Ok((0, true)),
                _ => gb().map(|b| (b, false)).map_err(|_| format!("{k}: expected a non-negative number or \"auto\"")),
            };
            let opt_s = || match v {
                Json::Null => Ok(None),
                _ => s().map(Some),
            };
            match k.as_str() {
                "socket" => c.socket = path()?,
                "socket_mode" => {
                    c.socket_mode = u32::from_str_radix(&s()?, 8).map_err(|_| "socket_mode: expected octal digits in a string, like \"600\"")?
                }
                "spool" => c.spool = opt_s()?.map(|p| PathBuf::from(expand_home(&p))),
                "transport" => {
                    c.transport = s()?;
                    if !["auto", "socket", "spool"].contains(&c.transport.as_str()) {
                        return Err("transport: expected \"auto\", \"socket\" or \"spool\"".into());
                    }
                }
                "store" => c.store = path()?,
                "store_cap_gb" => c.store_cap_bytes = gb()?,
                "store_floor_gb" => c.store_floor_bytes = gb()?,
                "store_max_age_days" => c.store_max_age_ms = (n()? * 86_400_000.0) as u64,
                "store_min_age_s" => c.store_min_age_ms = (n()? * 1000.0) as u64,
                "store_janitor_period_s" => c.store_janitor_period_ms = ((n()? * 1000.0) as u64).max(1000),
                "store_fsync" => c.store_fsync = b()?,
                "concurrency" => c.concurrency = (n()? as usize).max(1),
                "max_queue" => c.max_queue = n()? as usize,
                "thread_budget" => c.thread_budget = n()? as usize,
                "memory_soft_gb" => c.memory_soft_bytes = gb()?,
                "memory_hard_gb" => c.memory_hard_bytes = gb()?,
                "memory_release_wait_s" => c.memory_release_wait_s = n()?,
                "memory_victim_answer" => {
                    c.memory_answer = match s()?.as_str() {
                        "retry" => MemoryAnswer::Retry,
                        "killed" => MemoryAnswer::Killed,
                        _ => return Err("memory_victim_answer: expected \"retry\" or \"killed\"".into()),
                    }
                }
                "memory_check_gb" => (c.memory_check_bytes, c.memory_check_auto) = gb_or_auto()?,
                "memory_solo_gb" => (c.memory_solo_bytes, c.memory_solo_auto) = gb_or_auto()?,
                "memory_victim_min_gb" => c.memory_victim_min_bytes = gb()?,
                "memory_soft_drain" => c.memory_soft_drain = b()?,
                "memory_kill_wait_s" => c.memory_kill_wait_s = n()?,
                "memory_drain_s" => c.memory_drain_s = n()?,
                "memory_held_restart_s" => c.memory_held_restart_s = n()?,
                "memory_abort_gb" => c.memory_abort_bytes = gb()?,
                "memory_idle_exit_s" => c.memory_idle_exit_s = n()?,
                "memory_idle_restart_gb" => c.memory_idle_restart_bytes = gb()?,
                "memory_poll_ms" => c.memory_poll_ms = (n()? as u64).max(10),
                "shed_cooldown_ms" => c.shed_cooldown_ms = n()? as u64,
                "capacity_file" => c.capacity_file = opt_s()?.map(|p| PathBuf::from(expand_home(&p))),
                "capacity_hold_high" => c.capacity_hold_high = b()?,
                "capacity_key" => c.capacity_key = s()?,
                "capacity_disk_key" => c.capacity_disk_key = s()?,
                "capacity_poll_ms" => c.capacity_poll_ms = (n()? as u64).max(10),
                "niceness" => c.niceness = v.as_i64().filter(|x| (-20..=19).contains(x)).ok_or("niceness: expected -20..19")? as i32,
                "stock_lean" => c.stock_lean = path()?,
                "toolchain_id" => c.toolchain_id = s()?,
                "deps_fingerprint" => c.deps_fingerprint = s()?,
                "deps_by_content" => c.deps_by_content = b()?,
                "quarantine_hours" => c.quarantine_hours = n()?,
                "bug_dir" => c.bug_dir = opt_s()?.map(|p| PathBuf::from(expand_home(&p))),
                "bug_max_per_hour" => c.bug_max_per_hour = n()? as u64,
                "bug_max_mb" => c.bug_max_bytes = (n()? * (1u64 << 20) as f64) as u64,
                "crash_solo_s" => c.crash_solo_s = n()?,
                "stall_s" => c.stall_s = n()?,
                "warm_headers" => c.warm_headers = n()? as usize,
                "static_roots" => c.static_roots = paths()?,
                "engine" => c.engine = s()?,
                "engine_id" => c.engine_id = s()?,
                "cwd" => c.expected_cwd = opt_s()?,
                "lean_path" => c.expected_lean_path = opt_s()?,
                "env" => {
                    c.env_expected.clear();
                    for (name, val) in v.members() {
                        let val = val.as_str().ok_or(format!("env.{name}: expected a string"))?;
                        c.env_expected.push((name.clone(), val.to_string()));
                    }
                    c.env_expected.sort();
                }
                "env_ignored" => c.env_ignored = strings(v, k)?,
                "timeout_s" => c.timeout_s = n()?,
                "timeout_exit_code" => c.timeout_exit_code = n()? as i32,
                "cancel_exit_code" => c.cancel_exit_code = n()? as i32,
                "memory_exit_code" => c.memory_exit_code = n()? as i32,
                "cancel_grace_s" => c.cancel_grace_s = n()?,
                "cancel_grace_no_memory_s" => c.cancel_grace_no_memory_s = n()?,
                "max_lost_workers" => c.max_lost_workers = n()? as usize,
                "check_stack_mb" => c.check_stack_bytes = ((n()? * (1 << 20) as f64) as usize).max(1 << 20),
                "audit_fraction" => c.audit_fraction = n()?.min(1.0),
                "no_retention" => c.no_retention = b()?,
                "no_retention_keep_cores" => c.no_retention_keep_cores = b()?,
                "result_cache" => c.result_cache = b()?,
                "heartbeat_ms" => c.heartbeat_ms = n()? as u64,
                "client_stall_ms" => c.client_stall_ms = n()? as u64,
                "client_wait_s" => c.client_wait_ms = (n()? * 1000.0) as u64,
                "failover_sockets" => c.failover_sockets = paths()?.into_iter().map(PathBuf::from).collect(),
                "failover_wait_s" => c.failover_wait_ms = (n()? * 1000.0) as u64,
                "pipe_command" => c.pipe_command = paths()?,
                "pipe_sysroot" => c.pipe_sysroot = opt_s()?.map(|p| expand_home(&p)),
                "watchdog_period_s" => c.watchdog_period_ms = (n()? * 1000.0) as u64,
                "watchdog_probe_timeout_ms" => c.watchdog_probe_timeout_ms = (n()? as u64).max(1),
                "watchdog_probe_failures" => c.watchdog_probe_failures = (n()? as u32).max(1),
                "watchdog_import_s" => c.watchdog_import_ms = (n()? * 1000.0) as u64,
                "watchdog_abandoned_threads" => c.watchdog_abandoned_threads = n()? as u64,
                "watchdog_canary_idle_s" => c.watchdog_canary_idle_ms = (n()? * 1000.0) as u64,
                "watchdog_canary_timeout_s" => c.watchdog_canary_timeout_ms = ((n()? * 1000.0) as u64).max(1),
                _ if skip_unknown => {}
                other => return Err(format!("unknown setting \"{other}\"")),
            }
        }
        c.apply_no_retention();
        Ok(c)
    }

    /// `no_retention`: turns off what would write a submitted file's bytes to disk, whatever else the
    /// configuration says. Called after parsing, and again by whoever changes the settings later (the
    /// client's environment variables).
    pub fn apply_no_retention(&mut self) {
        if self.no_retention {
            self.audit_fraction = 0.0;
            self.spool = None;
            self.transport = "socket".to_string();
        }
    }

    /// The engine id that goes into the cache identity.
    pub fn effective_engine_id(&self) -> &str {
        if self.engine_id.is_empty() {
            &self.engine
        } else {
            &self.engine_id
        }
    }

    /// Threads one child process of the stock or pipe engine may use.
    pub fn threads_per_check(&self) -> Option<usize> {
        (self.thread_budget > 0).then(|| (self.thread_budget / self.concurrency.max(1)).max(1))
    }

    /// The toolchain's own library directory, derived from the stock binary's location.
    pub fn toolchain_lib(&self) -> Option<String> {
        let root = self.stock_lean.parent()?.parent()?;
        Some(root.join("lib").join("lean").to_str()?.to_string())
    }

    /// Decides whether a request's environment is one this server may answer for, and returns the part
    /// of it that enters the cache identity (everything `LEAN*` except `LEAN_PATH`, which is identified
    /// by content, and the ignored names). `Err` carries the reason the request is not served.
    pub fn admit_env(&self, cwd: &str, env: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
        if let Some(want) = &self.expected_cwd {
            if want != cwd {
                return Err("cwd differs from the configured one".into());
            }
        }
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        if let Some(want) = &self.expected_lean_path {
            if get("LEAN_PATH").unwrap_or("") != want {
                return Err("LEAN_PATH differs from the configured one".into());
            }
        }
        for (name, want) in &self.env_expected {
            if get(name) != Some(want.as_str()) {
                return Err(format!("{name} differs from the configured value"));
            }
        }
        let mut identity: Vec<(String, String)> = env
            .iter()
            .filter(|(name, _)| name != "LEAN_PATH" && !self.env_ignored.iter().any(|i| i == name))
            .cloned()
            .collect();
        identity.sort();
        Ok(identity)
    }

    /// Whether the search path root `abs` (see `roots::absolute_root`) is a static root.
    pub fn is_static_root(&self, abs: &str) -> bool {
        self.toolchain_lib().as_deref() == Some(abs) || self.static_roots.iter().any(|p| glob_match(p, abs))
    }

    /// The roots of `lean_path` as absolute paths if every one of them is static, else `None`.
    pub fn static_roots_of(&self, cwd: &str, lean_path: &str) -> Option<Vec<String>> {
        let mut roots = Vec::new();
        for entry in lean_path.split(':').filter(|e| !e.is_empty()) {
            let abs = crate::roots::absolute_root(cwd, entry);
            if !self.is_static_root(&abs) {
                return None;
            }
            roots.push(abs);
        }
        Some(roots)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_retention_turns_off_what_writes_the_file() {
        let c = Config::parse(r#"{"no_retention": true, "spool": "/s", "transport": "auto", "audit_fraction": 0.5, "bug_dir": "/b"}"#).unwrap();
        assert!(c.no_retention && c.spool.is_none() && c.transport == "socket" && c.audit_fraction == 0.0);
        assert!(!crate::bugs::Limits::of(&c).keep_contents);
        let d = Config::parse(r#"{"spool": "/s", "audit_fraction": 0.5}"#).unwrap();
        assert!(!d.no_retention && d.spool.is_some() && d.audit_fraction == 0.5 && crate::bugs::Limits::of(&d).keep_contents);
    }

    use super::*;

    #[test]
    fn the_lanes_limits_are_auto_by_default_and_take_numbers() {
        let c = Config::parse(r#"{"memory_soft_gb": 40, "memory_hard_gb": 48, "memory_abort_gb": 56}"#).unwrap();
        assert!(c.memory_check_auto && c.memory_solo_auto && !c.memory_soft_drain);
        // the RC1 box: 64 GB, soft 40, a 2 GB image: 60% of it less the image (not 0.6 x soft, 24 GB)
        assert_eq!(c.check_limit(64 * GB, 2 * GB), (64 * GB) * 3 / 5 - 2 * GB);
        assert!(c.check_limit(64 * GB, 2 * GB) > 36 * GB);
        assert_eq!(c.check_limit(16 * GB, 2 * GB), (16 * GB) * 3 / 5 - 2 * GB);
        // a large image: 0.4 x the machine, 0.6 x the soft limit at the least
        assert_eq!(c.check_limit(64 * GB, 30 * GB), 24 * GB);
        // every limit from the machine's memory (rc9k), the file's only where lower: a 63.2 GB VM
        // (lf-bench-3b, killed by the kernel at 58.3 GB) gets 0.60 / 0.70 / 0.80 of it, not 40/48/56
        let of = |ram: u64, f: f64| (ram as f64 * f) as u64;
        for ram in [63_200 * (GB / 1000), 67_400 * (GB / 1000), 64 * GB, 128 * GB] {
            let mut c2 = c.clone();
            let lines = c2.clamp_to_machine(ram);
            assert!(lines.last().unwrap().starts_with("memory limits on this machine"), "{lines:?}");
            assert_eq!(c2.memory_soft_bytes, (40 * GB).min(of(ram, 0.60)));
            assert_eq!(c2.memory_hard_bytes, (48 * GB).min(of(ram, 0.70)));
            assert_eq!(c2.memory_abort_bytes, (56 * GB).min(of(ram, 0.80)));
            let margin = Config::abort_margin_on(c2.memory_abort_bytes, ram);
            assert!(margin >= GB && c2.memory_abort_bytes + margin <= ram - (3 * GB).max(ram / 20), "{ram}");
            assert!(c2.memory_abort_bytes + margin < 58_300 * (GB / 1000) || ram > 64 * GB);
        }
        // a 16 GB machine: abort at most cap - 1 GiB, the others 1 GiB apart under it
        let mut c4 = Config::parse(r#"{"memory_soft_gb": 40, "memory_hard_gb": 48, "memory_abort_gb": 0}"#).unwrap();
        c4.clamp_to_machine(16 * GB);
        assert_eq!(c4.memory_abort_bytes, 12 * GB);
        assert_eq!((c4.memory_hard_bytes, c4.memory_soft_bytes), (11 * GB, of(16 * GB, 0.60)));
        assert!(c4.memory_abort_bytes + Config::abort_margin_on(c4.memory_abort_bytes, 16 * GB) <= 13 * GB);
        // unknown: nothing
        let mut c3 = c.clone();
        assert!(c3.clamp_to_machine(0).is_empty());
        assert_eq!(c3.memory_abort_bytes, 56 * GB);
        assert_eq!(c.solo_limit(2 * GB), 54 * GB);
        let c = Config::parse(r#"{"memory_check_gb": 10, "memory_solo_gb": 0, "memory_soft_drain": true}"#).unwrap();
        assert_eq!((c.check_limit(64 * GB, GB), c.solo_limit(GB), c.memory_soft_drain), (10 * GB, 0, true));
        let c = Config::parse(r#"{"memory_check_gb": "auto", "memory_solo_gb": "auto"}"#).unwrap();
        assert!(c.memory_check_auto && c.memory_solo_auto);
        assert!(Config::parse(r#"{"memory_check_gb": "big"}"#).is_err());
    }

    #[test]
    fn the_mac_file_parses() {
        let c = Config::parse(include_str!("../../../mac/leanfast.mac.json")).unwrap();
        assert_eq!((c.engine.as_str(), c.concurrency, c.niceness), ("embedded", 4, 10));
        assert!(c.memory_soft_bytes < c.memory_hard_bytes && c.memory_hard_bytes < c.memory_abort_bytes);
        assert_eq!((c.memory_abort_bytes, c.memory_idle_exit_s, c.client_wait_ms), (13 * GB, 1.0, 600_000));
        assert!(c.memory_answer == MemoryAnswer::Retry && c.memory_drain_s > 0.0 && c.deps_by_content);
        assert_eq!((c.memory_idle_restart_bytes, c.memory_check_bytes), (6 * GB, 0));
        assert!(c.watchdog_period_ms > 0 && c.watchdog_import_ms < (c.timeout_s * 1000.0) as u64);
    }

    #[test]
    fn a_setting_of_a_newer_version_stops_the_server_but_not_the_client() {
        let dir = std::env::temp_dir().join(format!("lf-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("newer.json");
        std::fs::write(&file, r#"{"stock_lean": "/tc/bin/lean", "a_setting_of_next_year": [1], "concurrency": 3}"#).unwrap();
        assert!(Config::load(&file).unwrap_err().contains("unknown setting \"a_setting_of_next_year\""));
        let c = Config::load_lenient(&file).unwrap();
        assert_eq!((c.stock_lean, c.concurrency), (PathBuf::from("/tc/bin/lean"), 3));
        // A known setting with a wrong value is an error for both.
        std::fs::write(&file, r#"{"concurrency": "many"}"#).unwrap();
        assert!(Config::load_lenient(&file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_linux_file_parses_and_bug_and_failover_settings_are_read() {
        let c = Config::parse(include_str!("../../../linux/leanfast.linux.json")).unwrap();
        let d = Config::default();
        assert_eq!((c.bug_dir.clone(), c.bug_max_per_hour, c.bug_max_bytes), (None, 20, 200 << 20));
        assert_eq!((c.failover_sockets.len(), c.failover_wait_ms), (0, d.failover_wait_ms));
        let c = Config::parse(r#"{"bug_dir": "/b", "bug_max_mb": 1.5, "failover_sockets": ["/x/s", "/y/s"], "failover_wait_s": 2.5}"#).unwrap();
        assert_eq!((c.bug_dir, c.bug_max_bytes), (Some(PathBuf::from("/b")), 3 << 19));
        assert_eq!((c.failover_sockets, c.failover_wait_ms), (vec![PathBuf::from("/x/s"), PathBuf::from("/y/s")], 2500));
    }

    #[test]
    fn the_example_file_parses_and_shows_the_defaults() {
        let c = Config::parse(include_str!("../../leanfast.example.json")).unwrap();
        let d = Config::default();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(c.socket, PathBuf::from(format!("{home}/lefttosolve/leanfast/run/leanfastd.sock")));
        assert_eq!(c.store, PathBuf::from(format!("{home}/lefttosolve/leanfast/store")));
        assert_eq!(c.static_roots, d.static_roots);
        assert_eq!(
            (c.concurrency, c.thread_budget, c.niceness, c.socket_mode, c.transport.as_str()),
            (d.concurrency, d.thread_budget, d.niceness, d.socket_mode, d.transport.as_str())
        );
        assert_eq!((c.concurrency, c.thread_budget, c.niceness), (4, 5, 10));
        assert_eq!(
            (c.memory_soft_bytes, c.memory_hard_bytes, c.memory_abort_bytes, c.memory_poll_ms, c.shed_cooldown_ms),
            (d.memory_soft_bytes, d.memory_hard_bytes, d.memory_abort_bytes, d.memory_poll_ms, d.shed_cooldown_ms)
        );
        assert_eq!(c.memory_idle_exit_s, d.memory_idle_exit_s);
        assert_eq!(
            (c.memory_release_wait_s, c.memory_drain_s, c.memory_idle_exit_s),
            (2.0, 60.0, 1.0)
        );
        assert_eq!(c.memory_answer, MemoryAnswer::Retry);
        assert_eq!(
            (c.memory_check_auto, c.memory_solo_auto, c.memory_soft_drain),
            (d.memory_check_auto, d.memory_solo_auto, d.memory_soft_drain)
        );
        assert_eq!((c.memory_check_auto, c.memory_solo_auto, c.memory_soft_drain), (true, true, false));
        assert_eq!((c.store_cap_bytes, c.store_floor_bytes), (d.store_cap_bytes, d.store_floor_bytes));
        assert_eq!((c.store_cap_bytes, c.store_floor_bytes), (100 * GB, 5 * GB));
        assert_eq!(
            (c.store_max_age_ms, c.store_min_age_ms, c.store_janitor_period_ms),
            (d.store_max_age_ms, d.store_min_age_ms, d.store_janitor_period_ms)
        );
        assert_eq!((c.store_max_age_ms, c.capacity_disk_key.as_str()), (7 * 86_400_000, "disk_level"));
        assert_eq!((c.capacity_file.clone(), c.capacity_key.as_str(), c.capacity_poll_ms), (None, "level", d.capacity_poll_ms));
        assert_eq!(c.env_ignored, d.env_ignored);
        assert_eq!(
            (c.timeout_s, c.timeout_exit_code, c.cancel_exit_code, c.memory_exit_code, c.cancel_grace_s),
            (d.timeout_s, 124, 130, 137, d.cancel_grace_s)
        );
        assert_eq!((c.audit_fraction, c.heartbeat_ms, c.client_stall_ms), (d.audit_fraction, d.heartbeat_ms, d.client_stall_ms));
        assert_eq!((c.client_wait_ms, d.client_wait_ms), (600_000, 600_000));
        assert_eq!(c.engine, d.engine);
        assert_eq!(
            (c.watchdog_period_ms, c.watchdog_probe_timeout_ms, c.watchdog_probe_failures, c.watchdog_import_ms),
            (d.watchdog_period_ms, d.watchdog_probe_timeout_ms, d.watchdog_probe_failures, d.watchdog_import_ms)
        );
        assert_eq!(
            (c.watchdog_abandoned_threads, c.watchdog_canary_idle_ms, c.watchdog_canary_timeout_ms),
            (d.watchdog_abandoned_threads, d.watchdog_canary_idle_ms, d.watchdog_canary_timeout_ms)
        );
        assert_eq!((c.watchdog_period_ms, c.watchdog_import_ms, c.watchdog_canary_idle_ms), (5_000, 600_000, 300_000));
    }

    #[test]
    fn parses_and_rejects() {
        let c = Config::parse(
            r#"{
            // where the server listens
            "socket": "/run/lf.sock", "socket_mode": "660", "spool": "/run/spool", "store": "/ssd/lf",
            # sizes
            "store_cap_gb": 1.5, "concurrency": 6, "memory_soft_gb": 10, "memory_hard_gb": 13.5,
            "thread_budget": 12, "capacity_file": "/x/capacity.json", "niceness": 5,
            "stock_lean": "/tc/bin/lean", "toolchain_id": "4.33.1", "deps_fingerprint": "m",
            "static_roots": ["/frozen/**"],
            "cwd": "/repo", "lean_path": "/a:/b", "timeout_s": 30, "audit_fraction": 0.1,
            "env": {"LEAN_ABORT_ON_PANIC": "1"}, "env_ignored": ["LEAN_NUM_THREADS"],
            "pipe_command": ["/x/lfengine", "serve", "/ssd/decl"]
        }"#,
        )
        .unwrap();
        assert_eq!(c.socket, PathBuf::from("/run/lf.sock"));
        assert_eq!(c.socket_mode, 0o660);
        assert_eq!(c.store_cap_bytes, 3 * GB / 2);
        assert_eq!(c.concurrency, 6);
        assert_eq!(c.memory_soft_bytes, 10 * GB);
        assert_eq!(c.memory_hard_bytes, 27 * GB / 2);
        assert_eq!(c.threads_per_check(), Some(2));
        assert_eq!(c.capacity_file, Some(PathBuf::from("/x/capacity.json")));
        assert_eq!(c.niceness, 5);
        assert_eq!(c.expected_lean_path.as_deref(), Some("/a:/b"));
        assert_eq!(c.pipe_command.len(), 3);
        assert_eq!(c.effective_engine_id(), "stock");
        assert!(Config::parse(r#"{"sockett": "x"}"#).unwrap_err().contains("unknown"));
        assert!(Config::parse(r#"{"concurrency": "x"}"#).is_err());
        assert!(Config::parse(r#"{"niceness": 40}"#).is_err());
        assert!(Config::parse("[]").is_err());
        let d = Config::parse("{}").unwrap();
        assert_eq!((d.concurrency, d.thread_budget, d.niceness), (4, 5, 10));
        assert_eq!((d.cancel_exit_code, d.memory_exit_code, d.timeout_exit_code), (130, 137, 124));
        assert_eq!(d.threads_per_check(), Some(1));
    }

    #[test]
    fn env_admission() {
        let mut c = Config::default();
        let e = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        // LEAN_PATH is identified by content elsewhere; LEAN_NUM_THREADS is ignored by default; any
        // other LEAN* variable is part of the identity.
        assert_eq!(c.admit_env("/x", &e(&[("LEAN_PATH", "/p")])).unwrap(), vec![]);
        assert_eq!(c.admit_env("/x", &e(&[("LEAN_NUM_THREADS", "2")])).unwrap(), vec![]);
        assert_eq!(c.admit_env("/x", &e(&[("LEAN_SYSROOT", "/s"), ("LEAN_PATH", "/p")])).unwrap(), e(&[("LEAN_SYSROOT", "/s")]));
        c.expected_cwd = Some("/repo".into());
        c.expected_lean_path = Some("/p".into());
        assert!(c.admit_env("/x", &e(&[("LEAN_PATH", "/p")])).is_err());
        assert!(c.admit_env("/repo", &e(&[("LEAN_PATH", "/q")])).is_err());
        assert!(c.admit_env("/repo", &[]).is_err());
        assert!(c.admit_env("/repo", &e(&[("LEAN_PATH", "/p")])).is_ok());
        c.env_expected = e(&[("LEAN_ABORT_ON_PANIC", "1")]);
        assert!(c.admit_env("/repo", &e(&[("LEAN_PATH", "/p")])).is_err());
        assert!(c.admit_env("/repo", &e(&[("LEAN_ABORT_ON_PANIC", "0"), ("LEAN_PATH", "/p")])).is_err());
        let ok = c.admit_env("/repo", &e(&[("LEAN_ABORT_ON_PANIC", "1"), ("LEAN_PATH", "/p")])).unwrap();
        assert_eq!(ok, e(&[("LEAN_ABORT_ON_PANIC", "1")]));
    }

    #[test]
    fn globs() {
        let p = "**/.lake/packages/*/.lake/build/lib/lean";
        assert!(glob_match(p, "/Users/x/repo/.lake/packages/mathlib/.lake/build/lib/lean"));
        assert!(!glob_match(p, "/Users/x/repo/.lake/packages/a/b/.lake/build/lib/lean"));
        assert!(!glob_match(p, "/Users/x/repo/.lake/build/lib/lean"));
        assert!(!glob_match(p, "/Users/x/repo/.lake/packages/mathlib/.lake/build/lib/lean/sub"));
        assert!(glob_match("/a/*/c", "/a/b/c") && !glob_match("/a/*/c", "/a/b/d/c") && glob_match("/a/**", "/a/b/d/c"));
        assert!(glob_match("", "") && !glob_match("", "x") && glob_match("*", "") && glob_match("**", "a/b"));
    }

    #[test]
    fn static_roots() {
        let c = Config { stock_lean: "/tc/bin/lean".into(), ..Config::default() };
        let pkg = "/r/.lake/packages/mathlib/.lake/build/lib/lean";
        assert_eq!(c.static_roots_of("/w", ""), Some(vec![]));
        assert_eq!(c.static_roots_of("/w", &format!("{pkg}:/tc/lib/lean/")), Some(vec![pkg.to_string(), "/tc/lib/lean".to_string()]));
        // A per-check overlay in front, or the project's own build directory, is not static.
        assert_eq!(c.static_roots_of("/w", &format!("/tmp/overlay-123:{pkg}")), None);
        assert_eq!(c.static_roots_of("/w", "/r/.lake/build/lib/lean"), None);
        // Relative entries are resolved against the working directory.
        assert_eq!(
            c.static_roots_of("/r", ".lake/packages/aesop/.lake/build/lib/lean"),
            Some(vec!["/r/.lake/packages/aesop/.lake/build/lib/lean".to_string()])
        );
        assert_eq!(c.static_roots_of("/r", "build"), None);
    }
}
