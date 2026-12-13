//! Which request took the server down: the in-flight journal, and the suspects of the servers before.
//!
//! `STORE/inflight.journal` is a file of fixed records of `RECORD` bytes, each a JSON object padded with
//! spaces and ended by a newline. Record 0 is the server: its pid, `"state"` (`"running"`, or
//! `"left"` with the cause once it leaves on its own), and its footprint at the last memory poll.
//! Every other record is a running check, or blank: its id, the hash of its bytes (the quarantine's
//! key), its file name, when it started, whether it runs alone (`solo`, `solo_ended`), and the engine's
//! memory figure for it at the last poll and the largest one. The scheduler thread writes it with
//! `pwrite`, a record at a time, without `fsync`: a process that dies leaves the records in the page
//! cache, and only a crash of the machine loses them. `mark_left` may be called from any thread.
//!
//! The next server reads it before it writes its own. A server that did not leave on its own (killed by
//! a signal, by the system for memory, or by the watchdog, whose cause it notes) crashed:
//! * a check that ran alone (`solo` without `solo_ended`) took it down: its bytes go into the
//!   quarantine (`Kind::Crash`);
//! * otherwise every check in flight gets a strike in `STORE/suspects.json`; one with two strikes goes
//!   into the quarantine. A suspect runs alone and isolated (`Sched::dispatch`), the oldest first,
//!   until it ends, or for `crash_solo_s`, after which other checks start beside it again and its
//!   record says so. A suspect that ends in a server is cleared. Strikes run out after
//!   `quarantine_hours`.
//! * the largest memory figures of the checks in flight are logged: the likely culprit when the system
//!   killed the process for memory.

use lf_core::identity::Key;
use lf_core::json::{quote, Json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The exit code of the answer for a file that crashed the server: the client ends by SIGABRT, as stock
/// does on a stack overflow (a shell shows 134).
pub const CRASH_EXIT: i32 = -libc::SIGABRT;

/// Bytes per record; longer file names are cut.
pub const RECORD: usize = 512;
const FILE_NAME_MAX: usize = 250;
/// A request in flight, or waiting for another run, at this many memory exits of servers before is
/// answered "killed" for memory once (`Sched::take_in`), not run toward another exit.
pub const MEMORY_KILL_STRIKES: u32 = 3;
/// Suspects kept at most; the oldest go.
const SUSPECTS_KEPT: usize = 256;

pub fn journal_file(root: &Path) -> PathBuf {
    root.join("inflight.journal")
}

pub fn suspects_file(root: &Path) -> PathBuf {
    root.join("suspects.json")
}

/// Where the bytes of a suspect are kept from the start of its run alone: if that run crashes the
/// server, the next one has the culprit's file for the bug report even if no client sends it again.
pub fn bytes_file(root: &Path, hash: &Key) -> PathBuf {
    root.join("crash").join(format!("{}.lean", hash.hex()))
}

/// One running check, as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub hash: Key,
    pub file: String,
    pub start_ms: u64,
    pub solo: bool,
    pub solo_ended: bool,
    /// The engine's figure at the last poll and the largest, in bytes.
    pub mem: u64,
    pub peak: u64,
    /// What the check's threads had touched at the last poll and the largest, where the host counts
    /// it per thread (`ServerOptions::thread_memory`); preferred to `mem` when the culprit is named.
    pub thread: Option<u64>,
    pub thread_peak: u64,
    /// It ran in the solo lane for memory (`Sched`): alone, after it was stopped for memory, or in
    /// flight at two memory exits of servers before.
    pub mem_solo: bool,
    /// Not running: a request held for another run after a stop for memory (`Crash::note_waiting`),
    /// noted when the server leaves for memory. Struck at every such exit, never cleared as "not the
    /// culprit": at `MEMORY_KILL_STRIKES` it is answered "killed" once (a restart loop otherwise).
    pub waiting: bool,
    /// It drove the memory exit (`Sched::restart`): the fastest grower(s) by its own threads, the
    /// largest holder when nothing grew, or a given-up check that kept its memory. When the exit names
    /// any, only those are struck (`attribute_memory`); the others were innocent bystanders.
    pub driver: bool,
}

impl Entry {
    fn json(&self) -> String {
        let mut file = self.file.clone();
        if file.len() > FILE_NAME_MAX {
            let mut n = FILE_NAME_MAX;
            while !file.is_char_boundary(n) {
                n -= 1;
            }
            file.truncate(n);
        }
        format!(
            "{{\"id\":{},\"hash\":\"{}\",\"file\":{},\"start_ms\":{},\"solo\":{},\"solo_ended\":{},\"mem\":{},\"peak\":{},\"thread\":{},\"thread_peak\":{},\"mem_solo\":{}{}}}",
            self.id,
            self.hash.hex(),
            quote(&file),
            self.start_ms,
            self.solo,
            self.solo_ended,
            self.mem,
            self.peak,
            self.thread.map_or("null".to_string(), |t| t.to_string()),
            self.thread_peak,
            self.mem_solo,
            if self.waiting { ",\"waiting\":true" } else if self.driver { ",\"driver\":true" } else { "" }
        )
    }

    fn parse(j: &Json) -> Option<Entry> {
        Some(Entry {
            id: j.get("id")?.as_u64()?,
            hash: Key::from_hex(j.get("hash")?.as_str()?)?,
            file: j.get("file")?.as_str()?.to_string(),
            start_ms: j.get("start_ms")?.as_u64()?,
            solo: j.get("solo")?.as_bool()?,
            solo_ended: j.get("solo_ended")?.as_bool()?,
            mem: j.get("mem")?.as_u64()?,
            peak: j.get("peak")?.as_u64()?,
            thread: j.get("thread").and_then(Json::as_u64),
            thread_peak: j.get("thread_peak").and_then(Json::as_u64).unwrap_or(0),
            mem_solo: j.get("mem_solo").and_then(Json::as_bool).unwrap_or(false),
            waiting: j.get("waiting").and_then(Json::as_bool).unwrap_or(false),
            driver: j.get("driver").and_then(Json::as_bool).unwrap_or(false),
        })
    }
}

/// What a server left in the journal.
#[derive(Debug, Default, PartialEq)]
pub struct Previous {
    pub pid: u64,
    /// `None`: it did not leave on its own. Otherwise the cause it noted.
    pub left: Option<String>,
    /// Left by the watchdog: counted as a crash.
    pub watchdog: bool,
    pub footprint: u64,
    pub at_ms: u64,
    pub entries: Vec<Entry>,
}

impl Previous {
    pub fn crashed(&self) -> bool {
        self.left.is_none() || self.watchdog
    }

    /// It left on its own for memory (`Sched::restart` with cause "memory": the abort limit, or the
    /// memory it held with nothing running).
    pub fn memory_exit(&self) -> bool {
        !self.watchdog && self.left.as_deref().is_some_and(|l| l.starts_with("restart (memory)"))
    }

    pub fn read(path: &Path) -> Option<Previous> {
        let bytes = fs::read(path).ok()?;
        let mut p = Previous::default();
        for (i, rec) in bytes.chunks(RECORD).enumerate() {
            let text = String::from_utf8_lossy(rec);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(j) = Json::parse(text) else { continue };
            if i == 0 {
                p.pid = j.get("pid").and_then(Json::as_u64)?;
                p.footprint = j.get("footprint").and_then(Json::as_u64).unwrap_or(0);
                p.at_ms = j.get("at_ms").and_then(Json::as_u64).unwrap_or(0);
                p.left = j.get("left").and_then(Json::as_str).map(str::to_string);
                p.watchdog = j.get("watchdog").and_then(Json::as_bool).unwrap_or(false);
            } else if let Some(e) = Entry::parse(&j) {
                p.entries.push(e);
            }
        }
        (p.pid != 0).then_some(p)
    }
}

fn padded(json: &str) -> Vec<u8> {
    let mut b = json.as_bytes().to_vec();
    b.truncate(RECORD - 1);
    b.resize(RECORD - 1, b' ');
    b.push(b'\n');
    b
}

/// The file and header of this process, for `mark_left` from any thread.
struct Header {
    file: File,
    pid: u32,
    left: AtomicBool,
}

static HEADER: OnceLock<Header> = OnceLock::new();

fn header_json(pid: u32, left: Option<(&str, bool)>, footprint: u64, at_ms: u64) -> String {
    let mut s = format!("{{\"pid\":{pid},\"state\":\"{}\"", if left.is_some() { "left" } else { "running" });
    let tail = format!(",\"footprint\":{footprint},\"at_ms\":{at_ms}}}");
    if let Some((cause, watchdog)) = left {
        // The record is `RECORD` bytes: a cause that lists many checks is cut (at a character) so that
        // the record stays whole JSON; cut by `padded`, the next server could not read it at all and
        // would take a memory exit for none.
        let room = (RECORD - 1).saturating_sub(s.len() + tail.len() + ",\"left\":,\"watchdog\":false".len());
        let mut cut = cause.to_string();
        while quote(&cut).len() > room {
            let mut n = cut.len().saturating_sub((quote(&cut).len() - room).max(4) + 3);
            while n > 0 && !cut.is_char_boundary(n) {
                n -= 1;
            }
            cut.truncate(n);
            cut.push_str("...");
        }
        s += &format!(",\"left\":{},\"watchdog\":{watchdog}", quote(&cut));
    }
    s + &tail
}

/// Notes in the journal that this process leaves on its own, for `cause`; `watchdog`: the watchdog
/// ends it (the next server counts that as a crash). Async-signal-safe it is not; it allocates.
pub fn mark_left(cause: &str, watchdog: bool) {
    if let Some(h) = HEADER.get() {
        h.left.store(true, SeqCst);
        let _ = h.file.write_all_at(&padded(&header_json(h.pid, Some((cause, watchdog)), 0, lf_core::platform::now_ms())), 0);
    }
}

/// The scheduler's side of the journal.
pub struct Journal {
    file: Option<File>,
    pid: u32,
    /// Record index (from 1) of each running check, and which records are free.
    slot_of: HashMap<u64, usize>,
    entries: HashMap<u64, Entry>,
    free: Vec<usize>,
    next_slot: usize,
    /// `mark_left` writes to this journal's file.
    registered: bool,
    /// `Journal::mark_left` was called: the header says so and stays.
    left: bool,
    pub writes: u64,
    pub write_ns: u64,
}

impl Journal {
    /// Reads what the server before left at `path`, then starts this server's journal there. Without a
    /// file it can write (`None` path, or an error), the journal writes nothing.
    pub fn open(path: Option<&Path>) -> (Journal, Option<Previous>, Option<String>) {
        // in unit tests only the test of `mark_left` registers
        Journal::open_with(path, !cfg!(test))
    }

    /// `register`: the file is the one `mark_left` writes to (once per process).
    fn open_with(path: Option<&Path>, register: bool) -> (Journal, Option<Previous>, Option<String>) {
        let pid = std::process::id();
        let mut j = Journal { file: None, pid, slot_of: HashMap::new(), entries: HashMap::new(), free: Vec::new(), next_slot: 1, registered: false, left: false, writes: 0, write_ns: 0 };
        let Some(path) = path else { return (j, None, None) };
        let prev = Previous::read(path);
        let opened = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path);
        let err = match opened {
            Ok(f) => {
                let _ = f.write_all_at(&padded(&header_json(pid, None, 0, lf_core::platform::now_ms())), 0);
                if let Some(dup) = register.then(|| f.try_clone().ok()).flatten() {
                    j.registered = HEADER.set(Header { file: dup, pid, left: AtomicBool::new(false) }).is_ok();
                }
                j.file = Some(f);
                None
            }
            Err(e) => Some(format!("the in-flight journal {} cannot be written ({e}): a crash will not be attributed", path.display())),
        };
        (j, prev, err)
    }

    fn write(&mut self, index: usize, json: &str) {
        let Some(f) = &self.file else { return };
        let t = std::time::Instant::now();
        let _ = f.write_all_at(&padded(json), (index * RECORD) as u64);
        self.writes += 1;
        self.write_ns += t.elapsed().as_nanos() as u64;
    }

    pub fn begin(&mut self, e: Entry) {
        let index = self.free.pop().unwrap_or_else(|| {
            self.next_slot += 1;
            self.next_slot - 1
        });
        let json = e.json();
        self.slot_of.insert(e.id, index);
        self.entries.insert(e.id, e);
        self.write(index, &json);
    }

    /// Changes the record of a running check, if it has one, and writes it if anything changed.
    pub fn update(&mut self, id: u64, f: impl FnOnce(&mut Entry)) {
        let (Some(&index), Some(e)) = (self.slot_of.get(&id), self.entries.get_mut(&id)) else { return };
        let before = e.clone();
        f(e);
        if *e != before {
            let json = e.json();
            self.write(index, &json);
        }
    }

    pub fn end(&mut self, id: u64) {
        let Some(index) = self.slot_of.remove(&id) else { return };
        self.entries.remove(&id);
        self.free.push(index);
        // A server on its way out keeps the records of what it was running for the next one: the
        // checks it stopped to leave were in flight at its exit.
        if self.left || (self.registered && HEADER.get().is_some_and(|h| h.left.load(SeqCst))) {
            return;
        }
        self.write(index, "");
    }

    pub fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries.get(&id)
    }

    /// `mark_left` for this journal's own file, whether or not it is the one of the process (several
    /// servers in one process, as in the tests).
    /// The first cause stays: a server that leaves for a restart and then stops (with an `on_restart`
    /// hook, as in the tests) left for the restart.
    pub fn mark_left(&mut self, cause: &str, watchdog: bool) {
        if self.left {
            return;
        }
        self.left = true;
        if self.registered {
            mark_left(cause, watchdog);
        } else if self.file.is_some() {
            let json = header_json(self.pid, Some((cause, watchdog)), 0, lf_core::platform::now_ms());
            self.write(0, &json);
        }
    }

    /// The server's record with this footprint (the scheduler's memory poll).
    pub fn footprint(&mut self, footprint: u64) {
        if self.left || (HEADER.get().is_some_and(|h| h.left.load(SeqCst)) && self.registered) {
            return;
        }
        let json = header_json(self.pid, None, footprint, lf_core::platform::now_ms());
        self.write(0, &json);
    }
}

/// A file that was in flight when a server crashed.
#[derive(Clone, Debug, PartialEq)]
pub struct Suspect {
    pub strikes: u32,
    pub file: String,
    pub at_ms: u64,
    /// The most its own threads held at the crash (0: not known): suspects run the smallest first.
    pub peak: u64,
}

/// A request in flight at memory exits of servers before (`attribute`): it is admitted in stages, and
/// alone after two (`Sched`).
#[derive(Clone, Debug, PartialEq)]
pub struct MemSuspect {
    pub strikes: u32,
    pub file: String,
    pub at_ms: u64,
    /// The most its own threads were seen to touch, in bytes (0 where the host does not count by thread).
    pub peak: u64,
}

#[derive(Default)]
pub struct Suspects {
    pub map: HashMap<Key, Suspect>,
    pub memory: HashMap<Key, MemSuspect>,
}

impl Suspects {
    pub fn load(path: &Path, keep_ms: u64, now_ms: u64) -> Suspects {
        let mut s = Suspects::default();
        let parsed = fs::read_to_string(path).ok().and_then(|t| Json::parse(&t).ok());
        for row in parsed.as_ref().and_then(|j| j.get("suspects")).and_then(Json::as_arr).unwrap_or(&[]) {
            let one = || {
                let key = Key::from_hex(row.get("hash")?.as_str()?)?;
                let s = Suspect {
                    strikes: row.get("strikes")?.as_u64()? as u32,
                    file: row.get("file")?.as_str()?.to_string(),
                    at_ms: row.get("at_ms")?.as_u64()?,
                    peak: row.get("peak").and_then(Json::as_u64).unwrap_or(0),
                };
                Some((key, s))
            };
            if let Some((k, v)) = one() {
                if now_ms.saturating_sub(v.at_ms) < keep_ms {
                    s.map.insert(k, v);
                }
            }
        }
        for row in parsed.as_ref().and_then(|j| j.get("memory")).and_then(Json::as_arr).unwrap_or(&[]) {
            let one = || {
                let key = Key::from_hex(row.get("hash")?.as_str()?)?;
                let m = MemSuspect {
                    strikes: row.get("strikes")?.as_u64()? as u32,
                    file: row.get("file")?.as_str()?.to_string(),
                    at_ms: row.get("at_ms")?.as_u64()?,
                    peak: row.get("peak").and_then(Json::as_u64).unwrap_or(0),
                };
                Some((key, m))
            };
            if let Some((k, v)) = one() {
                if now_ms.saturating_sub(v.at_ms) < keep_ms {
                    s.memory.insert(k, v);
                }
            }
        }
        s
    }

    pub fn to_json(&self) -> Json {
        let mut rows: Vec<_> = self.map.iter().collect();
        rows.sort_by_key(|(_, s)| std::cmp::Reverse(s.at_ms));
        let rows: Vec<Json> = rows
            .into_iter()
            .map(|(k, s)| Json::obj().with("hash", k.hex()).with("file", s.file.as_str()).with("strikes", s.strikes as u64).with("at_ms", s.at_ms).with("peak", s.peak))
            .collect();
        let mut mem: Vec<_> = self.memory.iter().collect();
        mem.sort_by_key(|(_, s)| std::cmp::Reverse(s.at_ms));
        let mem: Vec<Json> = mem
            .into_iter()
            .map(|(k, s)| {
                Json::obj().with("hash", k.hex()).with("file", s.file.as_str()).with("strikes", s.strikes as u64).with("at_ms", s.at_ms).with("peak", s.peak)
            })
            .collect();
        Json::obj().with("suspects", Json::Arr(rows)).with("memory", Json::Arr(mem))
    }

    /// Written at once, rarely: after a crash and when a suspect is cleared.
    pub fn save(&self, path: &Path) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, self.to_json().to_string()).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }

    fn trim(&mut self) {
        while self.map.len() > SUSPECTS_KEPT {
            let oldest = *self.map.iter().min_by_key(|(_, s)| s.at_ms).unwrap().0;
            self.map.remove(&oldest);
        }
        while self.memory.len() > SUSPECTS_KEPT {
            let oldest = *self.memory.iter().min_by_key(|(_, s)| s.at_ms).unwrap().0;
            self.memory.remove(&oldest);
        }
    }
}

/// What the start of a server makes of the journal its predecessor left.
#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    /// Files to quarantine as having crashed the server: hash, file name, detail.
    pub culprits: Vec<(Key, String, String)>,
    /// Files to quarantine as the culprit of a memory exit (it ran alone in the solo lane): hash, file
    /// name, the most its threads touched in bytes.
    pub memory_culprits: Vec<(Key, String, u64)>,
    /// The server before was ended by its watchdog: the checks in flight (hash, file name, why).
    pub watchdog_in_flight: Vec<(Key, String, String)>,
    /// Log lines.
    pub lines: Vec<String>,
    /// The suspects changed.
    pub changed: bool,
}

fn mb(b: u64) -> u64 {
    b >> 20
}

/// The previous server's end, applied to the suspects.
pub fn attribute(prev: &Previous, suspects: &mut Suspects, now_ms: u64) -> Verdict {
    attribute_on(prev, suspects, now_ms, 0)
}

/// The least a check's own threads held at a crash of the system's kind (`attribute_on`) for it to be a
/// suspect, on a machine with `ram` bytes: max(256 MB, 5% of it).
pub fn crash_suspect_bytes(ram: u64) -> u64 {
    (256u64 << 20).max(ram / 20)
}

/// `attribute` on a machine with `ram` bytes (0: unknown). A crash with the footprint at half the
/// machine's memory or more at the last poll, and every check's own figure known, is taken for the
/// system's out-of-memory killer: only a check whose own threads held `crash_suspect_bytes` is a
/// suspect; the others run again at once, as before the crash (rc9j, lf-bench-3b: the kernel killed the
/// server at 58.3 GB, and cd2ec91e0762_t, 11 MB at the kill, waited 1,484 s as a suspect for its turn
/// alone, and timed out).
pub fn attribute_on(prev: &Previous, suspects: &mut Suspects, now_ms: u64, ram: u64) -> Verdict {
    let mut v = Verdict::default();
    if prev.memory_exit() {
        return attribute_memory(prev, suspects, now_ms);
    }
    if !prev.crashed() {
        return v;
    }
    let how = if prev.watchdog {
        format!("was ended by its watchdog ({})", prev.left.as_deref().unwrap_or(""))
    } else {
        "ended without leaving on its own (a signal, or the system killed it)".to_string()
    };
    let at = lf_core::platform::rfc3339(prev.at_ms);
    if prev.entries.is_empty() {
        v.lines.push(format!("the server before (pid {}) {how}; no check was running (last noted {at}, footprint {} MB)", prev.pid, mb(prev.footprint)));
        return v;
    }
    let list: Vec<String> = prev.entries.iter().map(|e| format!("check {} ({})", e.id, e.file)).collect();
    v.lines.push(format!("the server before (pid {}) {how}; running: {} (last noted {at})", prev.pid, list.join(", ")));
    if prev.watchdog {
        for e in &prev.entries {
            v.watchdog_in_flight.push((e.hash, e.file.clone(), format!("in flight when the server before (pid {}) {how} at {at}", prev.pid)));
        }
    }
    // the memory figures: the likely culprit when the system killed the process for memory
    // per-thread figures where the host has them for every check: the engine's figure includes what
    // the process grew by beside the check
    let threads = prev.entries.iter().all(|e| e.thread.is_some());
    let size = |e: &Entry| if threads { e.thread_peak } else { e.peak };
    let mut by_peak: Vec<&Entry> = prev.entries.iter().collect();
    by_peak.sort_by_key(|e| std::cmp::Reverse(size(e)));
    if by_peak.first().is_some_and(|e| size(e) > 0) {
        let figs: Vec<String> = by_peak
            .iter()
            .take(3)
            .map(|e| match e.thread {
                Some(t) if threads => format!("check {} ({}) threads {} MB, largest {} MB (engine {} MB)", e.id, e.file, mb(t), mb(e.thread_peak), mb(e.mem)),
                _ => format!("check {} ({}) {} MB, largest {} MB", e.id, e.file, mb(e.mem), mb(e.peak)),
            })
            .collect();
        v.lines.push(format!("memory at the last poll: footprint {} MB; {}; if the system killed it for memory, the likely culprit is check {} ({})", mb(prev.footprint), figs.join("; "), by_peak[0].id, by_peak[0].file));
    }
    let alone: Vec<&Entry> = prev.entries.iter().filter(|e| e.solo && !e.solo_ended).collect();
    let guilty: Vec<&Entry> = if alone.len() == 1 { alone } else { Vec::new() };
    if let Some(g) = guilty.first() {
        v.culprits.push((g.hash, g.file.clone(), format!("it ran alone when the server crashed at {at}")));
        v.lines.push(format!("check {} ({}) ran alone: it crashed the server", g.id, g.file));
        if suspects.map.remove(&g.hash).is_some() {
            v.changed = true;
        }
        return v;
    }
    let least = crash_suspect_bytes(ram);
    let memory_like = threads && ram > 0 && prev.footprint >= ram / 2;
    let struck: Vec<&Entry> = if memory_like {
        for e in prev.entries.iter().filter(|e| e.thread_peak < least) {
            v.lines.push(format!(
                "check {} ({}) held {} MB at most by its own threads, under {} MB, at a crash with the footprint at {} MB of {} MB (the system's memory killer): not a suspect, the next request with its bytes runs at once",
                e.id,
                e.file,
                mb(e.thread_peak),
                mb(least),
                mb(prev.footprint),
                mb(ram)
            ));
            if suspects.map.remove(&e.hash).is_some() {
                v.changed = true;
            }
        }
        prev.entries.iter().filter(|e| e.thread_peak >= least).collect()
    } else {
        prev.entries.iter().collect()
    };
    // A check that was running at an earlier crash too is the culprit only if every other one was as
    // well: a fresh suspect may be the one (an innocent slow suspect ran beside it after its time alone).
    let fresh = struck.iter().any(|e| !suspects.map.contains_key(&e.hash));
    for e in struck {
        let s = suspects.map.entry(e.hash).or_insert(Suspect { strikes: 0, file: e.file.clone(), at_ms: now_ms, peak: 0 });
        s.strikes += 1;
        s.at_ms = now_ms;
        s.peak = s.peak.max(if threads { e.thread_peak } else { e.peak });
        v.changed = true;
        if s.strikes >= 2 && !fresh {
            v.culprits.push((e.hash, e.file.clone(), format!("it was running at {} crashes of the server, the last at {at}", s.strikes)));
            v.lines.push(format!("check {} ({}) was running at {} crashes: it is taken to have crashed the server", e.id, e.file, s.strikes));
        } else if s.strikes >= 2 {
            v.lines.push(format!("check {} ({}) was running at {} crashes, beside a new suspect: its bytes run alone next, for as long as they run", e.id, e.file, s.strikes));
        } else {
            v.lines.push(format!("check {} ({}) is a suspect: the next request with its bytes runs alone and isolated", e.id, e.file));
        }
    }
    for (k, _, _) in &v.culprits {
        suspects.map.remove(k);
    }
    suspects.trim();
    v
}

/// A memory exit of the server before: the one check that ran in the solo lane is the culprit; otherwise
/// every check in flight gets a memory strike (it is admitted in stages by this server, alone at its
/// second). Only a check's own threads' figure counts, never the engine's (the growth of the process).
fn attribute_memory(prev: &Previous, suspects: &mut Suspects, now_ms: u64) -> Verdict {
    let mut v = Verdict::default();
    let at = lf_core::platform::rfc3339(prev.at_ms);
    let why = prev.left.as_deref().unwrap_or("");
    // Requests held for another run after a stop for memory: the same request at repeated memory exits
    // is a restart loop (rc9e test_teardown: its requeued run waited behind a given-up check's memory,
    // the server left idle, the next took it from the spool and met the same), never "not the culprit".
    for e in prev.entries.iter().filter(|e| e.waiting) {
        let s = suspects.memory.entry(e.hash).or_insert(MemSuspect { strikes: 0, file: e.file.clone(), at_ms: now_ms, peak: 0 });
        s.strikes += 1;
        s.at_ms = now_ms;
        s.peak = s.peak.max(e.thread_peak);
        v.changed = true;
        let next = if s.strikes >= MEMORY_KILL_STRIKES {
            "is answered \"killed\" for memory, once".to_string()
        } else {
            format!("runs alone (solo lane); at {MEMORY_KILL_STRIKES} it is answered \"killed\" for memory")
        };
        v.lines.push(format!(
            "check {} ({}) waited for another run after a stop for memory when the server before (pid {}) left for memory at {at} ({why}), at {} memory exit(s): the next request with its bytes {next}",
            e.id, e.file, prev.pid, s.strikes
        ));
    }
    let running: Vec<&Entry> = prev.entries.iter().filter(|e| !e.waiting).collect();
    if running.is_empty() {
        v.lines.push(format!("the server before (pid {}) left for memory with no check running ({why})", prev.pid));
        suspects.trim();
        return v;
    }
    let mut by_thread: Vec<&Entry> = running.clone();
    by_thread.sort_by_key(|e| std::cmp::Reverse(e.thread_peak));
    let list: Vec<String> = by_thread.iter().map(|e| format!("check {} ({}) own threads {} MB", e.id, e.file, mb(e.thread_peak))).collect();
    v.lines.push(format!("the server before (pid {}) left for memory at {at} ({why}); in flight: {}", prev.pid, list.join(", ")));
    let solo: Vec<&Entry> = running.iter().copied().filter(|e| e.mem_solo).collect();
    if let [g] = solo.as_slice() {
        if is_memory_culprit(g.thread_peak, prev.footprint) {
            v.memory_culprits.push((g.hash, g.file.clone(), g.thread_peak));
            v.lines.push(format!("check {} ({}) ran alone in the solo lane: it is the culprit of the memory exit", g.id, g.file));
        } else {
            // the memory was someone else's: given-up threads', or what a forced stop left behind
            v.lines.push(format!(
                "check {} ({}) ran alone in the solo lane, but its own threads peaked at {} MB of a footprint of {} MB: not the culprit",
                g.id,
                g.file,
                mb(g.thread_peak),
                mb(prev.footprint)
            ));
        }
        if suspects.memory.remove(&g.hash).is_some() {
            v.changed = true;
        }
        return v;
    }
    // rc9/rc9b soaks: every check in flight was struck at each exit (11-13 of them), and the staged
    // re-admission of so many heavy files kept them waiting until their clients' deadlines (51 of 54
    // timeouts where stock answered). When the server named what drove the exit, only that is struck;
    // the others run again at once, ahead of new work (their clients send them with their run time).
    let named = running.iter().any(|e| e.driver);
    for e in running.iter().filter(|e| named && !e.driver) {
        v.lines.push(format!(
            "check {} ({}) was in flight at the memory exit but did not drive it: no strike; the next request with its bytes runs at once, ahead of new work",
            e.id, e.file
        ));
    }
    for e in running.into_iter().filter(|e| !named || e.driver) {
        let s = suspects.memory.entry(e.hash).or_insert(MemSuspect { strikes: 0, file: e.file.clone(), at_ms: now_ms, peak: 0 });
        s.strikes += 1;
        s.at_ms = now_ms;
        s.peak = s.peak.max(e.thread_peak);
        v.changed = true;
        let next = if s.strikes >= MEMORY_KILL_STRIKES {
            "is answered \"killed\" for memory, once"
        } else if s.strikes >= 2 { "runs alone (solo lane)" } else { "is admitted in stages (1, 2, 4 at a time)" };
        v.lines.push(format!("check {} ({}) was in flight at {} memory exit(s): the next request with its bytes {next}", e.id, e.file, s.strikes));
    }
    suspects.trim();
    v
}

/// Whether a check that ran alone at a memory exit is its culprit: its own threads peaked at a real part
/// of the footprint (1 GB and a quarter of it, when known). Below, the memory was held by something
/// else, and the file must not be answered "killed" for it.
pub fn is_memory_culprit(thread_peak: u64, footprint: u64) -> bool {
    thread_peak >= 1 << 30 && (footprint == 0 || thread_peak >= footprint / 4)
}

/// The scheduler's crash state: the journal, the suspects, and the suspect running alone.
pub struct Crash {
    pub journal: Journal,
    pub suspects: Suspects,
    suspects_path: Option<PathBuf>,
    root: Option<PathBuf>,
    /// Whether a solo run's bytes are kept for the bug bundle (`bytes_file`). Off under `no_retention`:
    /// the journal still names the file and its hash.
    pub keep_bytes: bool,
    /// The suspect that runs alone and since when; `None` once it has ended or run `solo_limit`.
    solo: Option<(u64, Instant)>,
    solo_limit: Duration,
    /// Suspects cleared, and runs that stopped being alone at `solo_limit`, by this server.
    pub cleared: u64,
    pub solo_runs: u64,
    pub solo_ended: u64,
}

impl Crash {
    /// Reads the journal of the server before (at `root`, the store) and starts this one's. The verdict
    /// says which files to quarantine and what to log; the last value, why nothing is journalled.
    pub fn start(root: Option<&Path>, quarantine_hours: f64, solo_s: f64, now_ms: u64) -> (Crash, Verdict, Option<String>) {
        Crash::start_on(root, quarantine_hours, solo_s, now_ms, 0)
    }

    /// `start` on a machine with `ram` bytes (`attribute_on`).
    pub fn start_on(root: Option<&Path>, quarantine_hours: f64, solo_s: f64, now_ms: u64, ram: u64) -> (Crash, Verdict, Option<String>) {
        let keep_ms = if quarantine_hours.is_finite() && quarantine_hours > 0.0 { (quarantine_hours * 3_600_000.0) as u64 } else { 0 };
        let jpath = root.map(journal_file);
        let (journal, prev, err) = Journal::open(jpath.as_deref());
        let suspects_path = root.map(suspects_file);
        let mut suspects = suspects_path.as_deref().map(|p| Suspects::load(p, keep_ms, now_ms)).unwrap_or_default();
        let verdict = match &prev {
            Some(p) => attribute_on(p, &mut suspects, now_ms, ram),
            None => Verdict::default(),
        };
        if keep_ms == 0 {
            suspects.map.clear();
        }
        let solo_limit = Duration::from_secs_f64(if solo_s.is_finite() && solo_s > 0.0 { solo_s } else { 0.0 });
        let c = Crash { journal, suspects, suspects_path, root: root.map(Path::to_path_buf), keep_bytes: true, solo: None, solo_limit, cleared: 0, solo_runs: 0, solo_ended: 0 };
        if verdict.changed {
            c.save_suspects();
        }
        (c, verdict, err)
    }

    fn save_suspects(&self) {
        if let Some(p) = &self.suspects_path {
            self.suspects.save(p);
        }
    }

    /// Whether these bytes were in flight at a crash. Costs nothing while there are no suspects.
    pub fn is_suspect(&self, contents: &[u8]) -> bool {
        self.suspect_peak(contents).is_some()
    }

    /// The most a suspect's own threads held at the crash, if these bytes were in flight at one.
    pub fn suspect_peak(&self, contents: &[u8]) -> Option<u64> {
        if self.suspects.map.is_empty() {
            return None;
        }
        self.suspects.map.get(&Key::of_contents(contents)).map(|s| s.peak)
    }

    /// A suspect runs alone from now on: nothing else is running and nothing starts beside it.
    pub fn begin_solo(&mut self, id: u64, now: Instant) {
        self.solo = Some((id, now));
        self.solo_runs += 1;
    }

    /// Whether a suspect runs alone.
    pub fn solo_blocks(&self) -> bool {
        self.solo.is_some()
    }

    pub fn solo_id(&self) -> Option<u64> {
        self.solo.map(|s| s.0)
    }

    /// A check starts on a thread.
    pub fn begin(&mut self, id: u64, contents: &[u8], file: &str, mem_solo: bool) {
        let solo = self.solo_id() == Some(id);
        let hash = Key::of_contents(contents);
        // the culprit's bytes for the bug bundle the next server files (`bytes_file`)
        if let (true, Some(root)) = (self.keep_bytes && (solo || mem_solo), &self.root) {
            let path = bytes_file(root, &hash);
            if !path.exists() {
                let _ = fs::create_dir_all(path.parent().unwrap());
                let _ = fs::write(&path, contents);
            }
        }
        self.journal.begin(Entry { id, hash, file: file.to_string(), start_ms: lf_core::platform::now_ms(), solo, solo_ended: false, mem: 0, peak: 0, thread: None, thread_peak: 0, mem_solo, waiting: false, driver: false });
    }

    /// A request held for another run after a stop for memory, noted when the server leaves for memory
    /// (`Entry::waiting`): the next server strikes it.
    pub fn note_waiting(&mut self, id: u64, contents: &[u8], file: &str, peak: u64) {
        self.journal.begin(Entry {
            id,
            hash: Key::of_contents(contents),
            file: file.to_string(),
            start_ms: lf_core::platform::now_ms(),
            solo: false,
            solo_ended: false,
            mem: 0,
            peak: 0,
            thread: None,
            thread_peak: peak,
            mem_solo: false,
            waiting: true,
            driver: false,
        });
    }

    /// A memory suspect answered "killed" for memory: cleared, so that a later request runs again.
    pub fn forget_memory_suspect(&mut self, contents: &[u8]) {
        if self.suspects.memory.remove(&Key::of_contents(contents)).is_some() {
            self.save_suspects();
        }
    }

    /// A memory suspect's strikes and the most its threads were seen to touch.
    pub fn memory_suspect(&self, contents: &[u8]) -> Option<(u32, u64)> {
        if self.suspects.memory.is_empty() {
            return None;
        }
        self.suspects.memory.get(&Key::of_contents(contents)).map(|m| (m.strikes, m.peak))
    }

    /// A check's engine call has returned: it did not take the server down. `finished`: it was not
    /// stopped for memory either (a memory suspect is then cleared).
    pub fn end(&mut self, id: u64, finished: bool) {
        if let Some(e) = self.journal.entry(id) {
            let crash = self.suspects.map.remove(&e.hash).is_some();
            let memory = finished && self.suspects.memory.remove(&e.hash).is_some();
            if crash {
                self.cleared += 1;
            }
            if crash || memory {
                self.save_suspects();
            }
        }
        self.journal.end(id);
        if self.solo_id() == Some(id) {
            self.solo = None;
        }
    }

    /// The thread of a check was given up on: it never returns, so a suspect running alone stops being
    /// alone now (others would wait for it for ever). Its journal entry stays: its thread is still in
    /// the process, and a crash it causes later names it. The log line.
    pub fn given_up(&mut self, id: u64) -> Option<String> {
        if self.solo_id() != Some(id) {
            return None;
        }
        self.solo = None;
        self.solo_ended += 1;
        self.journal.update(id, |e| e.solo_ended = true);
        let file = self.journal.entry(id).map(|e| e.file.clone()).unwrap_or_default();
        Some(format!("check {id} ({file}), a suspect of a crash running alone, was given up on: other checks start again"))
    }

    /// The suspect running alone has run `solo_limit`: others start beside it again. The log line.
    pub fn tick(&mut self, now: Instant) -> Option<String> {
        let (id, since) = self.solo?;
        if self.solo_limit.is_zero() || now.duration_since(since) < self.solo_limit {
            return None;
        }
        // a suspect of two crashes runs alone until it ends: its next crash names it
        let hash = self.journal.entry(id).map(|e| e.hash);
        if hash.and_then(|h| self.suspects.map.get(&h)).is_some_and(|s| s.strikes >= 2) {
            return None;
        }
        self.solo = None;
        self.solo_ended += 1;
        self.journal.update(id, |e| e.solo_ended = true);
        let file = self.journal.entry(id).map(|e| e.file.clone()).unwrap_or_default();
        Some(format!("check {id} ({file}), a suspect of a crash, has run alone for {} s: other checks start beside it again", self.solo_limit.as_secs_f64()))
    }

    /// The memory poll: the engine's figure for a running check, and the process's footprint.
    pub fn memory(&mut self, id: u64, mem: u64, peak: u64, thread: Option<u64>) {
        self.journal.update(id, |e| {
            e.mem = mem;
            e.peak = e.peak.max(peak);
            e.thread = thread;
            e.thread_peak = e.thread_peak.max(thread.unwrap_or(0));
        });
    }

    /// What `status` shows.
    pub fn to_json(&self) -> Json {
        let n = self.journal.writes.max(1);
        Json::obj()
            .with("suspects", self.suspects.to_json().get("suspects").cloned().unwrap_or(Json::Null))
            .with("solo", self.solo_id().map(Json::from).unwrap_or(Json::Null))
            .with("solo_runs", self.solo_runs)
            .with("solo_ended", self.solo_ended)
            .with("cleared", self.cleared)
            .with("journal_writes", self.journal.writes)
            .with("journal_us_per_write", self.journal.write_ns as f64 / n as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, bytes: &[u8], solo: bool, solo_ended: bool, peak: u64) -> Entry {
        Entry { id, hash: Key::of_contents(bytes), file: format!("f{id}.lean"), start_ms: 5, solo, solo_ended, mem: peak / 2, peak, thread: None, thread_peak: 0, mem_solo: false, waiting: false, driver: false }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lf-crashlog-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn left_for_memory(entries: Vec<Entry>) -> Previous {
        Previous { pid: 7, left: Some("restart (memory): footprint 57000 MB is over the abort limit".into()), entries, ..Previous::default() }
    }

    #[test]
    fn a_memory_exit_strikes_what_was_in_flight_and_the_second_sends_it_to_the_solo_lane() {
        let mut s = Suspects::default();
        let mut a = entry(1, b"a", false, false, 0);
        a.thread = Some(5 << 30);
        a.thread_peak = 9 << 30;
        let b = entry(2, b"b", false, false, 0);
        let v = attribute(&left_for_memory(vec![a.clone(), b.clone()]), &mut s, 100);
        assert!(v.changed && v.culprits.is_empty() && v.memory_culprits.is_empty());
        // not a crash: no crash strikes
        assert!(s.map.is_empty());
        assert_eq!(s.memory.get(&a.hash).map(|m| (m.strikes, m.peak)), Some((1, 9 << 30)));
        assert_eq!(s.memory.get(&b.hash).map(|m| m.strikes), Some(1));
        let v = attribute(&left_for_memory(vec![a.clone()]), &mut s, 200);
        assert!(v.lines.iter().any(|l| l.contains("2 memory exit(s)") && l.contains("solo lane")), "{:?}", v.lines);
        assert_eq!(s.memory.get(&a.hash).map(|m| m.strikes), Some(2));
        // alone in the solo lane at the next exit: the culprit
        let mut a2 = a.clone();
        a2.mem_solo = true;
        let v = attribute(&left_for_memory(vec![a2]), &mut s, 300);
        assert_eq!(v.memory_culprits, [(a.hash, a.file.clone(), 9 << 30)]);
        assert!(!s.memory.contains_key(&a.hash));
        // alone with about nothing of its own at an exit of a server that held 41 GB: not the culprit
        let mut c = entry(3, b"c", false, false, 0);
        c.mem_solo = true;
        c.thread_peak = 2 << 20;
        let mut p = left_for_memory(vec![c.clone()]);
        p.footprint = 41_000 << 20;
        let v = attribute(&p, &mut s, 310);
        assert!(v.memory_culprits.is_empty(), "{:?}", v.lines);
        assert!(v.lines.iter().any(|l| l.contains("not the culprit")), "{:?}", v.lines);
        // the table survives the file
        let path = tmp("memsuspects").join("suspects.json");
        s.save(&path);
        let back = Suspects::load(&path, 1000, 300);
        assert_eq!(back.memory, s.memory);
    }

    /// rc9e test_teardown: a request waiting for its next run at memory exits is struck at each, never
    /// cleared as "not the culprit", and at `MEMORY_KILL_STRIKES` the next server answers it once.
    #[test]
    fn a_request_waiting_at_memory_exits_is_struck_at_each() {
        let mut s = Suspects::default();
        let mut w = entry(4, b"w", false, false, 0);
        w.waiting = true;
        w.mem_solo = true;
        w.thread_peak = 300 << 20;
        let mut p = left_for_memory(vec![w.clone()]);
        p.footprint = 400 << 20;
        for n in 1..=MEMORY_KILL_STRIKES {
            let v = attribute(&p, &mut s, 100 + u64::from(n));
            assert!(v.changed && v.memory_culprits.is_empty(), "{:?}", v.lines);
            assert_eq!(s.memory.get(&w.hash).map(|m| (m.strikes, m.peak)), Some((n, 300 << 20)), "{:?}", v.lines);
            assert!(v.lines.iter().any(|l| l.contains("waited for another run")), "{:?}", v.lines);
        }
        // beside a running check: both struck, the running one as before
        let r = entry(5, b"r", false, false, 0);
        let v = attribute(&left_for_memory(vec![w.clone(), r.clone()]), &mut s, 200);
        assert_eq!(s.memory.get(&w.hash).map(|m| m.strikes), Some(MEMORY_KILL_STRIKES + 1));
        assert_eq!(s.memory.get(&r.hash).map(|m| m.strikes), Some(1), "{:?}", v.lines);
        // the record, with the longest file name, fits
        w.file = "x".repeat(400);
        let back = Entry::parse(&Json::parse(&w.json()).unwrap()).unwrap();
        assert!(back.waiting && w.json().len() < RECORD);
        assert!(!Entry::parse(&Json::parse(&r.json()).unwrap()).unwrap().waiting);
    }

    #[test]
    fn a_memory_exit_record_survives_the_journal() {
        let mut e = entry(3, b"c", false, false, 10);
        e.mem_solo = true;
        e.file = "x".repeat(400);
        let j = Json::parse(&e.json()).unwrap();
        let back = Entry::parse(&j).unwrap();
        assert!(back.mem_solo && e.json().len() < RECORD);
    }

    #[test]
    fn the_journal_reads_back_what_was_written() {
        let d = tmp("journal");
        let path = journal_file(&d);
        let (mut j, prev, err) = Journal::open_with(Some(&path), false);
        assert!(prev.is_none() && err.is_none());
        j.begin(entry(1, b"a", false, false, 0));
        j.begin(entry(2, b"b", false, false, 0));
        j.begin(entry(3, "c\"\n é".as_bytes(), true, false, 0));
        j.end(2);
        j.update(3, |e| {
            e.mem = 7 << 20;
            e.peak = 9 << 20;
        });
        j.update(1, |e| e.file = "x".repeat(2000));
        j.footprint(123);
        let p = Previous::read(&path).unwrap();
        assert_eq!(p.pid, std::process::id() as u64);
        assert!(p.crashed());
        assert_eq!(p.footprint, 123);
        assert_eq!(p.entries.len(), 2);
        assert_eq!(p.entries[0].id, 1);
        assert_eq!(p.entries[0].file.len(), FILE_NAME_MAX);
        assert_eq!(p.entries[1].id, 3);
        assert_eq!(p.entries[1].peak, 9 << 20);
        // a record freed is used again
        j.begin(entry(4, b"d", false, false, 0));
        assert_eq!(fs::metadata(&path).unwrap().len(), 4 * RECORD as u64);
        // the next server starts a fresh journal after reading this one
        let (_j2, prev2, _) = Journal::open_with(Some(&path), false);
        assert_eq!(prev2.unwrap().entries.len(), 3);
        assert!(Previous::read(&path).unwrap().entries.is_empty());
    }

    /// rc9j, lf-bench-3b: the kernel killed the server at 58.3 GB; cd2ec91e0762_t, 11 MB at the kill,
    /// waited 1,484 s as a suspect for its turn alone. At a crash with the footprint at half the machine
    /// or more and every own figure known, only checks that held max(256 MB, 5%) are suspects, and the
    /// smallest of them runs first (`Suspect::peak`). Without the machine's memory, all are, as before.
    #[test]
    fn at_a_crash_for_memory_only_checks_that_held_a_real_share_are_suspects() {
        let ram = 63u64 << 30;
        let with = |id: u64, bytes: &[u8], held: u64| {
            let mut e = entry(id, bytes, false, false, held);
            e.thread = Some(held);
            e.thread_peak = held;
            e
        };
        let p = Previous {
            pid: 1,
            footprint: 58 << 30,
            entries: vec![with(1, b"big", 46 << 30), with(2, b"tiny", 11 << 20), with(3, b"mid", 4 << 30), with(4, b"small", 2 << 30)],
            ..Default::default()
        };
        assert!(p.crashed());
        let mut s = Suspects::default();
        let v = attribute_on(&p, &mut s, 10, ram);
        assert!(v.changed, "{v:?}");
        let peak = |b: &[u8]| s.map.get(&Key::of_contents(b)).map(|x| x.peak);
        // 5% of 63 GB is 3.15 GB: big and mid are suspects, with their peaks; tiny and small run at once
        assert_eq!((peak(b"big"), peak(b"mid"), peak(b"tiny"), peak(b"small")), (Some(46 << 30), Some(4 << 30), None, None), "{v:?}");
        assert!(v.lines.iter().any(|l| l.contains("check 2 (") && l.contains("not a suspect")), "{v:?}");
        // the peaks survive a restart of the server
        let d = std::env::temp_dir().join(format!("lf-crash-peak-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        s.save(&d.join("suspects.json"));
        let back = Suspects::load(&d.join("suspects.json"), u64::MAX, 20);
        assert_eq!(back.map.get(&Key::of_contents(b"mid")).map(|x| x.peak), Some(4 << 30));
        let _ = fs::remove_dir_all(&d);
        // the machine's memory unknown, or the footprint low (no sign of the memory killer): all four
        let mut s = Suspects::default();
        attribute(&p, &mut s, 10);
        assert_eq!(s.map.len(), 4);
        let low = Previous { footprint: 8 << 30, ..p };
        let mut s = Suspects::default();
        attribute_on(&low, &mut s, 10, ram);
        assert_eq!(s.map.len(), 4);
    }

    #[test]
    fn a_server_that_left_is_no_crash_unless_the_watchdog_ended_it() {
        let mut p = Previous { pid: 1, left: Some("stop".into()), entries: vec![entry(1, b"a", false, false, 0)], ..Default::default() };
        let mut s = Suspects::default();
        assert_eq!(attribute(&p, &mut s, 10), Verdict::default());
        p.watchdog = true;
        let v = attribute(&p, &mut s, 10);
        assert!(v.changed && s.map.len() == 1, "{v:?}");
    }

    #[test]
    fn first_crash_strikes_everyone_then_the_solo_run_is_the_culprit() {
        let mut s = Suspects::default();
        let crash1 = Previous { pid: 1, entries: vec![entry(1, b"a", false, false, 0), entry(2, b"b", false, false, 0)], ..Default::default() };
        let v = attribute(&crash1, &mut s, 10);
        assert!(v.culprits.is_empty());
        assert_eq!(s.map.len(), 2);
        // `b` runs alone in the next server and it crashes again
        let crash2 = Previous { pid: 2, entries: vec![entry(7, b"b", true, false, 0)], ..Default::default() };
        let v = attribute(&crash2, &mut s, 20);
        assert_eq!(v.culprits.len(), 1);
        assert_eq!(v.culprits[0].0, Key::of_contents(b"b"));
        assert!(!s.map.contains_key(&Key::of_contents(b"b")) && s.map.contains_key(&Key::of_contents(b"a")));
    }

    #[test]
    fn a_suspect_whose_solo_ended_is_quarantined_at_its_second_strike() {
        let mut s = Suspects::default();
        let c1 = Previous { pid: 1, entries: vec![entry(1, b"a", false, false, 0)], ..Default::default() };
        attribute(&c1, &mut s, 10);
        let c2 = Previous { pid: 2, entries: vec![entry(2, b"a", true, true, 0), entry(3, b"z", false, false, 0)], ..Default::default() };
        // beside a fresh suspect: `a` is not quarantined yet
        let v = attribute(&c2, &mut s, 20);
        assert!(v.culprits.is_empty(), "{v:?}");
        assert_eq!(s.map.get(&Key::of_contents(b"a")).unwrap().strikes, 2);
        assert_eq!(s.map.get(&Key::of_contents(b"z")).unwrap().strikes, 1);
        // only old suspects at the next crash: those are quarantined
        let c3 = Previous { pid: 3, entries: vec![entry(4, b"a", false, false, 0), entry(5, b"z", true, true, 0)], ..Default::default() };
        let v = attribute(&c3, &mut s, 30);
        assert_eq!(v.culprits.len(), 2, "{v:?}");
        assert!(s.map.is_empty());
    }

    #[test]
    fn a_suspect_of_two_crashes_runs_alone_without_a_time_limit() {
        let d = tmp("nolimit");
        let (mut c, _, _) = Crash::start(Some(&d), 24.0, 0.001, 1);
        c.suspects.map.insert(Key::of_contents(b"a"), Suspect { strikes: 2, file: "a".into(), at_ms: 1, peak: 0 });
        c.suspects.map.insert(Key::of_contents(b"b"), Suspect { strikes: 1, file: "b".into(), at_ms: 1, peak: 0 });
        let t = Instant::now();
        c.begin_solo(1, t);
        c.begin(1, b"a", "a.lean", false);
        assert_eq!(fs::read(bytes_file(&d, &Key::of_contents(b"a"))).unwrap(), b"a");
        assert!(c.tick(t + Duration::from_secs(5)).is_none() && c.solo_blocks());
        c.end(1, true);
        assert!(!c.solo_blocks() && !c.suspects.map.contains_key(&Key::of_contents(b"a")));
        c.begin_solo(2, t);
        c.begin(2, b"b", "b.lean", false);
        assert!(c.tick(t + Duration::from_secs(5)).is_some() && !c.solo_blocks());
        assert!(c.journal.entry(2).unwrap().solo_ended);
    }

    #[test]
    fn without_kept_bytes_a_solo_run_leaves_only_its_hash_in_the_journal() {
        let d = tmp("nobytes");
        let (mut c, _, _) = Crash::start(Some(&d), 24.0, 0.001, 1);
        c.keep_bytes = false;
        c.begin_solo(1, Instant::now());
        c.begin(1, b"secret a", "a.lean", false);
        c.begin(2, b"secret b", "b.lean", true);
        assert!(!bytes_file(&d, &Key::of_contents(b"secret a")).exists() && !d.join("crash").exists());
        assert_eq!(c.journal.entry(1).unwrap().hash, Key::of_contents(b"secret a"));
        assert!(c.journal.entry(2).unwrap().mem_solo);
    }

    #[test]
    fn the_largest_memory_figure_is_named() {
        let mut s = Suspects::default();
        let p = Previous { pid: 1, footprint: 9 << 30, entries: vec![entry(1, b"a", false, false, 1 << 30), entry(2, b"b", false, false, 5 << 30)], ..Default::default() };
        let v = attribute(&p, &mut s, 1);
        assert!(v.lines.iter().any(|l| l.contains("likely culprit is check 2 (f2.lean)")), "{:?}", v.lines);
        // per-thread figures, where every check has one, decide
        let mut p = p;
        p.entries[0].thread = Some(3 << 30);
        p.entries[0].thread_peak = 4 << 30;
        p.entries[1].thread = Some(1 << 30);
        p.entries[1].thread_peak = 1 << 30;
        let v = attribute(&p, &mut Suspects::default(), 1);
        assert!(v.lines.iter().any(|l| l.contains("likely culprit is check 1 (f1.lean)") && l.contains("threads 3072 MB")), "{:?}", v.lines);
    }

    #[test]
    fn suspects_survive_a_restart_and_run_out() {
        let d = tmp("suspects");
        let path = suspects_file(&d);
        let mut s = Suspects::default();
        s.map.insert(Key::of_contents(b"a"), Suspect { strikes: 1, file: "a.lean".into(), at_ms: 1000, peak: 0 });
        s.save(&path);
        assert_eq!(Suspects::load(&path, 10_000, 5000).map.len(), 1);
        assert_eq!(Suspects::load(&path, 10_000, 20_000).map.len(), 0);
    }

    #[test]
    fn a_long_cause_is_cut_and_the_header_stays_readable() {
        let long = format!("restart (memory): footprint 5000 MB is over the abort limit; checks running: {}", "1 (é.lean) engine estimate no figure after 0.0 s, ".repeat(40));
        let json = header_json(7, Some((&long, false)), 0, 1);
        assert!(json.len() < RECORD, "{}", json.len());
        let j = Json::parse(&json).unwrap();
        let left = j.get("left").and_then(Json::as_str).unwrap();
        assert!(left.starts_with("restart (memory): footprint 5000 MB") && left.ends_with("..."), "{left}");
        let short = header_json(7, Some(("restart (memory): x", false)), 0, 1);
        assert_eq!(Json::parse(&short).unwrap().get("left").and_then(Json::as_str), Some("restart (memory): x"));
    }

    #[test]
    fn mark_left_is_read_as_leaving() {
        let d = tmp("left");
        let path = journal_file(&d);
        // HEADER is process-wide: only this test sets it
        let (mut j, _, _) = Journal::open_with(Some(&path), true);
        j.begin(entry(1, b"a", false, false, 0));
        mark_left("restart: memory", false);
        j.footprint(5);
        let p = Previous::read(&path).unwrap();
        assert_eq!(p.left.as_deref(), Some("restart: memory"));
        assert!(!p.crashed() && p.entries.len() == 1);
    }
}
