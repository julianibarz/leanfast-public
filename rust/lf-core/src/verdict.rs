//! The verdict log (one JSON line per answered request), the audit sampler and the audit record.

use crate::identity::Key;
use crate::json::Json;
use crate::platform;
use crate::proto::{Dec, Enc, ProtoError};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

/// Which path produced the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerPath {
    /// Replayed from the whole-file result cache.
    Cache,
    /// This request ran the engine.
    Engine,
    /// Joined an identical request that was already in flight.
    Shared,
    /// No verdict: the check could not be checked (the engine declined or panicked twice, the
    /// request was not admitted). The client exits with 70.
    Error,
    /// The check hit the per-check timeout.
    Timeout,
    /// The check was cancelled through the kill API, or its last client left.
    Cancelled,
    /// The check was cancelled to bring the process back under its memory limit.
    Memory,
    /// The check was cancelled because the machine's capacity level was critical.
    Capacity,
    /// The client went away before there was an answer (killed by its caller, usually).
    Abandoned,
    /// The server left for a fresh process; the client was told to send the request again.
    Retry,
    /// Not an answer: this attempt of the check was stopped for memory, and the check runs again in
    /// the server while its client waits. The line of the attempt that answers follows.
    MemoryRetry,
    /// Not an answer: the engine declined or panicked on this attempt, and the check runs once more,
    /// isolated (`Engine::check_isolated`), while its client waits.
    Rerun,
    /// The file is in quarantine for having crashed a server (`leanfastd::crashlog`). The client ends
    /// by SIGABRT, as stock does on a stack overflow.
    Crash,
    /// Not an answer: a retry (a request whose check ran in a server that left, or was stopped for
    /// memory) was admitted to the queue, or started. The line of the attempt that answers follows.
    Progress,
}

impl AnswerPath {
    pub const ALL: [AnswerPath; 14] = [
        AnswerPath::Cache,
        AnswerPath::Engine,
        AnswerPath::Shared,
        AnswerPath::Error,
        AnswerPath::Timeout,
        AnswerPath::Cancelled,
        AnswerPath::Memory,
        AnswerPath::Capacity,
        AnswerPath::Abandoned,
        AnswerPath::Retry,
        AnswerPath::MemoryRetry,
        AnswerPath::Rerun,
        AnswerPath::Crash,
        AnswerPath::Progress,
    ];

    /// The path's position in [`AnswerPath::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AnswerPath::Cache => "cache",
            AnswerPath::Engine => "engine",
            AnswerPath::Shared => "shared",
            AnswerPath::Error => "error",
            AnswerPath::Timeout => "timeout",
            AnswerPath::Cancelled => "cancelled",
            AnswerPath::Memory => "memory",
            AnswerPath::Capacity => "capacity",
            AnswerPath::Abandoned => "abandoned",
            AnswerPath::Retry => "retry",
            AnswerPath::MemoryRetry => "memory_retry",
            AnswerPath::Rerun => "rerun",
            AnswerPath::Crash => "crash",
            AnswerPath::Progress => "progress",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Verdict<'a> {
    pub time_ms: u64,
    /// The request's number in order of arrival. Lines are appended in the order the answers were
    /// logged, which under load is not always the order of arrival.
    pub seq: u64,
    pub key: Option<&'a Key>,
    pub file: &'a str,
    pub cwd: &'a str,
    /// `None` when the client got no exit code from the server (retry, abandoned, a line that is not an answer).
    pub exit_code: Option<i32>,
    /// Wall time from the request's arrival to its answer.
    pub duration_ms: f64,
    pub path: AnswerPath,
    pub check_id: Option<u64>,
    pub queue_ms: Option<f64>,
    pub run_ms: Option<f64>,
    /// The engine's own figures (a JSON value as text), or empty.
    pub stats_json: &'a str,
    /// Marked for re-checking with stock Lean.
    pub audit: bool,
    pub reason: &'a str,
    pub transport: &'a str,
    /// How the request's dependencies were identified: "fingerprint" (by the engine, by content),
    /// "static" (only static roots on the search path) or "unknown" (not cacheable). Empty if the
    /// request did not get that far.
    pub deps: &'a str,
    /// `queue_ms` by what kept the check from starting, in milliseconds; `Some` whenever `queue_ms` is.
    pub hold_ms: Option<&'a [(&'a str, f64)]>,
    /// Milliseconds from the request's arrival until it was queued (or answered, if it got no
    /// further), by part, as far as the request got.
    pub pre_ms: &'a [(&'a str, f64)],
    /// What the dependency fingerprint cost this request: files read and hashed, files found
    /// remembered, bytes read, time to list and `stat`, time to read and hash.
    pub deps_files: Option<crate::roots::Cost>,
    /// The engine's figure for the check at the last memory poll while it ran, and the largest, in bytes.
    /// Signed: a figure that went below zero in the engine's arithmetic shows as negative.
    pub mem: Option<(i64, i64)>,
    /// Fresh memory the check's own threads touched (`threadmem`), in bytes, where the host counts it.
    pub mem_thread: Option<u64>,
    /// The most the check's own threads held (the allocator's live bytes where there is the count) and
    /// the per-check limit of its lane, at which it would have been stopped (0: none), in bytes.
    pub mem_peak_limit: Option<(u64, u64)>,
    /// What the quarantine or the memory limits did to this request or its check.
    pub events: &'a [&'a str],
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn mb(bytes: i64) -> f64 {
    (bytes as f64 / 1048576.0 * 10.0).round() / 10.0
}

fn parts(parts: &[(&str, f64)]) -> Json {
    parts.iter().fold(Json::obj(), |j, (name, v)| j.with(name, round3(*v)))
}

impl Verdict<'_> {
    /// One line of JSON without the trailing newline.
    pub fn to_line(&self) -> String {
        let mut j = Json::obj()
            .with("t", platform::rfc3339(self.time_ms))
            .with("ts", self.time_ms)
            .with("seq", self.seq)
            .with("key", self.key.map(|k| k.hex()))
            .with("file", self.file)
            .with("cwd", self.cwd)
            .with("code", self.exit_code)
            .with("ms", round3(self.duration_ms))
            .with("path", self.path.as_str())
            .with("via", self.transport);
        if !self.deps.is_empty() {
            j = j.with("deps", self.deps);
        }
        if let Some(id) = self.check_id {
            j = j.with("id", id);
        }
        if let Some(q) = self.queue_ms {
            j = j.with("queue_ms", round3(q));
        }
        if let Some(r) = self.run_ms {
            j = j.with("run_ms", round3(r));
        }
        if let Some(h) = self.hold_ms {
            j = j.with("hold_ms", parts(h));
        }
        if !self.pre_ms.is_empty() {
            j = j.with("pre_ms", parts(self.pre_ms));
        }
        if let Some(c) = self.deps_files {
            let ms = |ns: u64| round3(ns as f64 / 1e6);
            j = j.with(
                "deps_files",
                Json::obj()
                    .with("hashed", c.hashed)
                    .with("remembered", c.remembered)
                    .with("bytes", c.bytes)
                    .with("walk_ms", ms(c.walk_ns))
                    .with("hash_ms", ms(c.hash_ns)),
            );
        }
        if let Some((last, peak)) = self.mem {
            j = j.with("mem_last_mb", mb(last)).with("mem_peak_mb", mb(peak));
        }
        if let Some(t) = self.mem_thread {
            j = j.with("mem_thread_mb", mb(t as i64));
        }
        if let Some((peak, limit)) = self.mem_peak_limit {
            j = j.with("mem_own_peak_mb", mb(peak as i64)).with("mem_stop_at_mb", mb(limit as i64));
        }
        if !self.events.is_empty() {
            j = j.with("events", self.events.iter().map(|e| Json::from(*e)).collect::<Vec<_>>());
        }
        if self.audit {
            j = j.with("audit", true);
        }
        if !self.reason.is_empty() {
            j = j.with("reason", self.reason);
        }
        if !self.stats_json.is_empty() {
            // Re-serialised so that whatever the engine sent cannot break the one-line format.
            let stats = Json::parse(self.stats_json).unwrap_or_else(|_| Json::Str(self.stats_json.to_string()));
            j = j.with("stats", stats);
        }
        j.to_string()
    }
}

/// Decides whether a rejection is marked for audit. Uniform over (key, sequence number, salt), so the
/// same file is not always or never picked. `fraction` 0 marks nothing, 1 marks everything.
pub fn sample(key: &Key, seq: u64, salt: u64, fraction: f64) -> bool {
    if fraction <= 0.0 {
        return false;
    }
    if fraction >= 1.0 {
        return true;
    }
    let mut buf = [0u8; 48];
    buf[..32].copy_from_slice(&key.0);
    buf[32..40].copy_from_slice(&seq.to_le_bytes());
    buf[40..].copy_from_slice(&salt.to_le_bytes());
    let h = crate::identity::checksum(&buf);
    let x = u64::from_le_bytes(h[..8].try_into().unwrap());
    (x as f64) < fraction * (u64::MAX as f64)
}

/// Appends lines to `verdicts/YYYY-MM-DD.jsonl` (UTC days). Owned by the writer thread.
pub struct VerdictLog {
    dir: PathBuf,
    day: String,
    file: Option<File>,
}

impl VerdictLog {
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(VerdictLog { dir, day: String::new(), file: None })
    }

    pub fn append(&mut self, time_ms: u64, line: &str) -> io::Result<()> {
        let day = platform::utc_day(time_ms);
        if self.file.is_none() || day != self.day {
            let path = self.dir.join(format!("{day}.jsonl"));
            self.file = Some(File::options().create(true).append(true).open(path)?);
            self.day = day;
        }
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        // One write per line: lines from several processes appending to one file do not interleave.
        self.file.as_mut().unwrap().write_all(&buf)
    }
}

/// Everything needed to repeat a check with stock Lean later, plus the answer that was given.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuditRecord {
    pub key_hex: String,
    pub time_ms: u64,
    pub file_name: String,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub main_module: Option<String>,
    pub contents: Vec<u8>,
    pub stdout: Vec<u8>,
    pub exit_code: i32,
    /// `AnswerPath::as_str` of the answer.
    pub path: String,
}

const AUDIT_MAGIC: u32 = 0x3141_464c; // "LFA1"

impl AuditRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u32(AUDIT_MAGIC);
        e.str(&self.key_hex);
        e.u64(self.time_ms);
        e.str(&self.file_name);
        e.str(&self.cwd);
        e.pairs(&self.env);
        e.opt_str(self.main_module.as_deref());
        e.bytes(&self.contents);
        e.bytes(&self.stdout);
        e.i32(self.exit_code);
        e.str(&self.path);
        e.0
    }

    pub fn decode(bytes: &[u8]) -> Result<AuditRecord, ProtoError> {
        let mut d = Dec::new(bytes);
        if d.u32()? != AUDIT_MAGIC {
            return Err(ProtoError("not an audit record"));
        }
        let r = AuditRecord {
            key_hex: d.str()?,
            time_ms: d.u64()?,
            file_name: d.str()?,
            cwd: d.str()?,
            env: d.pairs()?,
            main_module: d.opt_str()?,
            contents: d.bytes()?.to_vec(),
            stdout: d.bytes()?.to_vec(),
            exit_code: d.i32()?,
            path: d.str()?,
        };
        d.finish()?;
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_is_one_json_object() {
        let key = Key([7; 32]);
        let v = Verdict {
            time_ms: 1_795_910_399_123,
            seq: 7,
            key: Some(&key),
            file: "a \"b\".lean",
            cwd: "/w",
            exit_code: Some(1),
            duration_ms: 1.23456,
            path: AnswerPath::Engine,
            check_id: Some(4),
            queue_ms: Some(0.5),
            run_ms: Some(0.7),
            stats_json: "{\n \"cmds\": 3\n}",
            audit: true,
            reason: "",
            transport: "socket",
            deps: "static",
            hold_ms: Some(&[("capacity", 9341.0004), ("slot", 12.0)]),
            pre_ms: &[("deps", 140.2), ("cache", 0.3)],
            deps_files: Some(crate::roots::Cost { hashed: 2, remembered: 9, bytes: 4096, walk_ns: 1_234_567, hash_ns: 89_000 }),
            mem: Some((-1083179008, 3 << 20)),
            mem_thread: Some(5 << 20),
            mem_peak_limit: Some((7 << 20, 6000 << 20)),
            events: &["check_limit", "quarantined"],
        };
        let line = v.to_line();
        assert!(!line.contains('\n'));
        let j = Json::parse(&line).unwrap();
        assert_eq!(j.get("code").unwrap().as_i64(), Some(1));
        assert_eq!(j.get("path").unwrap().as_str(), Some("engine"));
        assert_eq!(j.get("file").unwrap().as_str(), Some("a \"b\".lean"));
        assert_eq!(j.get("stats").unwrap().get("cmds").unwrap().as_u64(), Some(3));
        assert_eq!(j.get("ms").unwrap().as_f64(), Some(1.235));
        assert_eq!(j.get("audit").unwrap().as_bool(), Some(true));
        assert_eq!(j.get("t").unwrap().as_str(), Some("2026-11-28T23:59:59.123Z"));
        assert_eq!(j.get("hold_ms").unwrap().to_string(), "{\"capacity\":9341,\"slot\":12}");
        assert_eq!(j.get("pre_ms").unwrap().to_string(), "{\"deps\":140.2,\"cache\":0.3}");
        assert_eq!(j.get("deps_files").unwrap().to_string(), "{\"hashed\":2,\"remembered\":9,\"bytes\":4096,\"walk_ms\":1.235,\"hash_ms\":0.089}");
        assert_eq!((j.get("mem_last_mb").unwrap().as_f64(), j.get("mem_peak_mb").unwrap().as_f64()), (Some(-1033.0), Some(3.0)));
        assert_eq!(j.get("events").unwrap().to_string(), "[\"check_limit\",\"quarantined\"]");
        assert_eq!(j.get("mem_thread_mb").unwrap().as_f64(), Some(5.0));
        assert_eq!((j.get("mem_own_peak_mb").unwrap().as_f64(), j.get("mem_stop_at_mb").unwrap().as_f64()), (Some(7.0), Some(6000.0)));
        let fb = Verdict { exit_code: None, stats_json: "not json", audit: false, hold_ms: None, pre_ms: &[], deps_files: None, mem: None, mem_thread: None, mem_peak_limit: None, events: &[], ..v };
        let j = Json::parse(&fb.to_line()).unwrap();
        assert_eq!(j.get("code"), Some(&Json::Null));
        assert_eq!(j.get("stats").unwrap().as_str(), Some("not json"));
        assert!(j.get("audit").is_none());
        assert!(["hold_ms", "pre_ms", "deps_files", "mem_last_mb", "mem_thread_mb", "events"].iter().all(|k| j.get(k).is_none()));
    }

    #[test]
    fn sampler_fraction() {
        let key = Key([3; 32]);
        assert!(!sample(&key, 1, 2, 0.0));
        assert!(sample(&key, 1, 2, 1.0));
        let n = (0..20_000).filter(|i| sample(&key, *i, 99, 0.05)).count();
        assert!((800..1200).contains(&n), "{n}");
    }

    #[test]
    fn audit_record_round_trip() {
        let r = AuditRecord {
            key_hex: "ab".into(),
            time_ms: 9,
            file_name: "f.lean".into(),
            cwd: "/w".into(),
            env: vec![("LEAN_PATH".into(), "/p".into())],
            main_module: Some("F".into()),
            contents: b"x".to_vec(),
            stdout: b"err\n".to_vec(),
            exit_code: 1,
            path: "engine".into(),
        };
        assert_eq!(AuditRecord::decode(&r.encode()).unwrap(), r);
        assert!(AuditRecord::decode(&r.encode()[1..]).is_err());
    }
}
