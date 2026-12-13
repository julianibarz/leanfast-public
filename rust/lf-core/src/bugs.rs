//! Bug bundles: every answer that is not a verdict and is not a deliberate stop (no verdict, 75;
//! internal error, 70) leaves a directory with what it takes to reproduce it, so that the failure is
//! caught and fixed instead of retried.
//!
//! `BUG_DIR/<UTC time>-<content hash>/`: the checked file under its own name, `bug.json` (argv, cwd,
//! LEAN_PATH, toolchain and dependency ids, release, answer and reason, request and check ids, who
//! filed it) and, from the server, `server.log` (the lines about the check, then the last 200). A
//! bundle is written under a temporary name and renamed into place. A file whose bytes were filed
//! already is only counted (a `seen-*` mark in the first bundle). At most `max_per_hour` new bundles
//! are filed in any hour and `max_bytes` in all.
//!
//! The server keeps its last log lines in a fixed table of atomics (`remember_log`, called from
//! `platform::write_stderr`), so that it can copy them into a bundle without a lock.

use crate::json::Json;
use crate::platform;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::*};

/// The release this binary belongs to: `LF_RELEASE_VERSION` and `LF_GIT_COMMIT` at build time.
pub const VERSION: &str = match option_env!("LF_RELEASE_VERSION") {
    Some(v) => v,
    None => "dev",
};
pub const COMMIT: &str = match option_env!("LF_GIT_COMMIT") {
    Some(v) => v,
    None => "unknown",
};

pub const LOG_TAIL: usize = 200;
const SLOTS: usize = 256;
const SLOT_WORDS: usize = 128;

struct Slot {
    /// 2 × generation, plus 1 while a writer fills the slot.
    seq: AtomicU64,
    len: AtomicU64,
    words: [AtomicU64; SLOT_WORDS],
}

static NEXT: AtomicU64 = AtomicU64::new(0);
static RING: [Slot; SLOTS] =
    [const { Slot { seq: AtomicU64::new(0), len: AtomicU64::new(0), words: [const { AtomicU64::new(0) }; SLOT_WORDS] } }; SLOTS];

/// Keeps `line` (its first 1 KiB) among the last log lines. Atomics only: callable from any thread,
/// also one that is being stopped, and from a signal handler.
pub fn remember_log(line: &str) {
    let g = NEXT.fetch_add(1, Relaxed) + 1;
    let s = &RING[(g as usize) % SLOTS];
    s.seq.store(2 * g + 1, Release);
    let b = line.as_bytes();
    let n = b.len().min(SLOT_WORDS * 8);
    for (i, w) in s.words.iter().enumerate().take(n.div_ceil(8)) {
        let mut chunk = [0u8; 8];
        let end = (i * 8 + 8).min(n);
        chunk[..end - i * 8].copy_from_slice(&b[i * 8..end]);
        w.store(u64::from_le_bytes(chunk), Relaxed);
    }
    s.len.store(n as u64, Relaxed);
    s.seq.store(2 * g, Release);
}

/// The last log lines, oldest first, with their generation numbers. A line being written is left out.
pub fn recent_log() -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for s in &RING {
        let a = s.seq.load(Acquire);
        if a == 0 || a % 2 == 1 {
            continue;
        }
        let n = (s.len.load(Relaxed) as usize).min(SLOT_WORDS * 8);
        let mut b = Vec::with_capacity(n);
        for w in s.words.iter().take(n.div_ceil(8)) {
            b.extend_from_slice(&w.load(Relaxed).to_le_bytes());
        }
        b.truncate(n);
        if s.seq.load(Acquire) == a {
            out.push((a / 2, String::from_utf8_lossy(&b).trim_end().to_string()));
        }
    }
    out.sort();
    out
}

/// The text of `server.log`: the lines that contain one of `about`, then the last `LOG_TAIL`.
pub fn log_about(about: &[String]) -> String {
    let lines = recent_log();
    let mut out = format!("# lines with {}\n", about.join(" or "));
    for (_, l) in lines.iter().filter(|(_, l)| about.iter().any(|a| l.contains(a.as_str()))) {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&format!("# the last {LOG_TAIL} lines\n"));
    for (_, l) in lines.iter().skip(lines.len().saturating_sub(LOG_TAIL)) {
        out.push_str(l);
        out.push('\n');
    }
    out
}

/// Whether the log holds a line about check `id` written after generation `after`.
pub fn logged_since(id: u64, after: u64) -> bool {
    let mine = format!("check {id} ");
    recent_log().iter().any(|(g, l)| *g > after && l.contains(&mine))
}

pub fn log_generation() -> u64 {
    NEXT.load(Relaxed)
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub per_hour: u64,
    pub max_bytes: u64,
    /// Off (`no_retention`): the bundle names the file and its hash (`content_hash`) but does not hold its
    /// bytes.
    pub keep_contents: bool,
}

impl Limits {
    pub fn of(cfg: &crate::config::Config) -> Limits {
        Limits { per_hour: cfg.bug_max_per_hour, max_bytes: cfg.bug_max_bytes, keep_contents: !cfg.no_retention }
    }
}

/// What a bundle holds.
pub struct Report<'a> {
    /// "client" or "server".
    pub origin: &'a str,
    /// What happened, for sorting runaway files from defects: `timeout`, `memory-culprit`,
    /// `memory-victim`, `given-up`, `watchdog`, `crash`, `stall`, `internal-error`, `quarantine`,
    /// `no-answer` (the client's), ...
    pub kind: &'a str,
    pub file: &'a str,
    pub contents: Option<&'a [u8]>,
    pub argv: &'a [String],
    pub cwd: &'a str,
    pub lean_path: Option<&'a str>,
    pub toolchain_id: &'a str,
    pub deps_fingerprint: &'a str,
    pub exit_code: i32,
    pub reason: &'a str,
    pub request_id: Option<u64>,
    pub check_id: Option<u64>,
    pub log: Option<String>,
    /// A directory copied into the bundle as `attached/NAME` (a stall's stack dump).
    pub attach: Option<&'a Path>,
    /// More files of the bundle: name and text (a crash's journal records).
    pub extra: &'a [(&'a str, String)],
}

#[derive(Debug, PartialEq)]
pub enum Filed {
    New { id: String, dir: PathBuf },
    /// These bytes were filed already, as `id`; this one was counted there.
    Again { id: String, dir: PathBuf },
    /// Over a limit: nothing written.
    Limited(String),
}

impl Filed {
    /// The line the client prints after `leanfast: `.
    pub fn line(&self) -> String {
        match self {
            Filed::New { id, dir } => format!("bug filed: {id} ({})", dir.display()),
            Filed::Again { id, dir } => format!("bug filed: {id} ({}; these bytes were filed before)", dir.display()),
            Filed::Limited(why) => format!("bug not filed: {why}"),
        }
    }
}

fn hash_of(r: &Report) -> String {
    let mut h = blake3::Hasher::new();
    match r.contents {
        Some(c) => {
            h.update(b"file\0");
            h.update(c);
        }
        None => {
            h.update(b"no file\0");
            h.update(r.file.as_bytes());
        }
    }
    h.finalize().to_hex()[..12].to_string()
}

/// "20261129T075201Z" from the time of the call.
/// Bundles this process has filed: the sequence number in a bundle's id.
static FILED: AtomicU64 = AtomicU64::new(0);

fn stamp(ms: u64) -> String {
    let t = platform::rfc3339(ms);
    format!("{}{}{}T{}{}{}Z", &t[0..4], &t[5..7], &t[8..10], &t[11..13], &t[14..16], &t[17..19])
}

fn stamp_ms(name: &str) -> Option<u64> {
    let b = name.as_bytes();
    if b.len() < 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| name.get(r)?.parse::<u64>().ok();
    platform::ms_of_utc(n(0..4)?, n(4..6)?, n(6..8)?, n(9..11)?, n(11..13)?, n(13..15)?)
}

fn dir_bytes(p: &Path) -> u64 {
    let Ok(d) = fs::read_dir(p) else { return 0 };
    d.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            _ => e.metadata().map_or(0, |m| m.len()),
        })
        .sum()
}

/// Copies the files of `from` into `to`, subdirectories too; links are not followed.
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)?.flatten() {
        let t = e.file_type()?;
        if t.is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()))?;
        } else if t.is_file() {
            fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

fn safe_name(file: &str) -> String {
    let base = Path::new(file).file_name().and_then(|n| n.to_str()).unwrap_or("file.lean");
    let s: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if s.is_empty() || s.starts_with('.') || s == "bug.json" || s == "server.log" { format!("file-{s}") } else { s }
}

/// Files a bundle in `dir` (made if missing).
pub fn file(dir: &Path, limits: &Limits, r: &Report) -> Result<Filed, String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    fs::create_dir_all(dir).map_err(err)?;
    let now = platform::now_ms();
    let hash = hash_of(r);
    let suffix = format!("-{hash}");
    let mut recent = 0u64;
    let mut bytes = 0u64;
    for e in fs::read_dir(dir).map_err(err)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if name.ends_with(&suffix) {
            let mark = e.path().join(format!("seen-{}-{}-{}", stamp(now), std::process::id(), now % 1000));
            let _ = fs::write(&mark, format!("{}\n{}\n", r.exit_code, r.reason));
            return Ok(Filed::Again { id: name, dir: e.path() });
        }
        if stamp_ms(&name).is_some_and(|t| now.saturating_sub(t) < 3_600_000) {
            recent += 1;
        }
        bytes += dir_bytes(&e.path());
    }
    if recent >= limits.per_hour {
        return Ok(Filed::Limited(format!("{recent} bundles in the last hour in {} (bug_max_per_hour)", dir.display())));
    }
    let kept = r.contents.filter(|_| limits.keep_contents);
    let size = kept.map_or(0, |c| c.len() as u64)
        + r.log.as_ref().map_or(0, |l| l.len() as u64)
        + r.attach.map_or(0, dir_bytes)
        + r.extra.iter().map(|(_, t)| t.len() as u64).sum::<u64>()
        + 4096;
    if bytes + size > limits.max_bytes {
        return Ok(Filed::Limited(format!("{} holds {bytes} bytes (bug_max_mb)", dir.display())));
    }
    // the milliseconds and this process's count of bundles: two bundles of one second sort in the
    // order they were filed, and ids never collide
    let seq = FILED.fetch_add(1, Relaxed) + 1;
    let id = format!("{}-{:03}-{seq:04}{suffix}", stamp(now), now % 1000);
    let tmp = dir.join(format!(".tmp-{id}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let write = || -> std::io::Result<()> {
        fs::create_dir(&tmp)?;
        let name = safe_name(r.file);
        if let Some(c) = kept {
            fs::write(tmp.join(&name), c)?;
        }
        let j = Json::obj()
            .with("id", id.as_str())
            .with("time", platform::rfc3339(now))
            .with("origin", r.origin)
            .with("kind", r.kind)
            .with("file", r.file)
            .with("saved_as", kept.map(|_| name.clone()))
            .with("content_hash", r.contents.map(|c| crate::identity::Key::of_contents(c).hex()))
            .with("content_bytes", r.contents.map(|c| c.len() as u64))
            .with("argv", Json::Arr(r.argv.iter().map(|a| Json::from(a.as_str())).collect()))
            .with("cwd", r.cwd)
            .with("lean_path", r.lean_path)
            .with("toolchain_id", r.toolchain_id)
            .with("deps_fingerprint", r.deps_fingerprint)
            .with("release", VERSION)
            .with("commit", COMMIT)
            .with("exit_code", r.exit_code)
            .with("reason", r.reason)
            .with("request_id", r.request_id)
            .with("check_id", r.check_id)
            .with("pid", std::process::id() as u64)
            .with("attached", r.attach.map(|a| a.display().to_string()))
            .with("extra", Json::Arr(r.extra.iter().map(|(n, _)| Json::from(*n)).collect()));
        fs::write(tmp.join("bug.json"), format!("{j}\n"))?;
        if let Some(log) = &r.log {
            fs::write(tmp.join("server.log"), log)?;
        }
        if let Some(a) = r.attach {
            let name = a.file_name().map_or("dir".into(), |n| n.to_string_lossy().into_owned());
            copy_dir(a, &tmp.join("attached").join(name))?;
        }
        for (n, text) in r.extra {
            fs::write(tmp.join(safe_name(n)), text)?;
        }
        Ok(())
    };
    let final_dir = dir.join(&id);
    match write().and_then(|_| fs::rename(&tmp, &final_dir)) {
        Ok(()) => Ok(Filed::New { id, dir: final_dir }),
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            // Another process filed the same bytes in the same second.
            if final_dir.exists() || matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty) {
                return Ok(Filed::Again { id, dir: final_dir });
            }
            Err(err(e))
        }
    }
}

/// The bundles in `dir`, oldest first: id, time, origin, file, exit code, reason, times seen again.
pub fn list(dir: &Path) -> Result<Json, String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(d) => d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    names.sort();
    let mut out = Vec::new();
    for n in names {
        let p = dir.join(&n);
        let j = fs::read_to_string(p.join("bug.json")).ok().and_then(|t| Json::parse(&t).ok());
        let get = |k: &str| j.as_ref().and_then(|j| j.get(k)).cloned().unwrap_or(Json::Null);
        let again = fs::read_dir(&p).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("seen-")).count()).unwrap_or(0);
        out.push(
            Json::obj()
                .with("id", n.as_str())
                .with("time", get("time"))
                .with("origin", get("origin"))
                .with("kind", get("kind"))
                .with("file", get("file"))
                .with("exit_code", get("exit_code"))
                .with("reason", get("reason"))
                .with("seen_again", again)
                .with("bytes", dir_bytes(&p)),
        );
    }
    Ok(Json::obj().with("dir", dir.display().to_string()).with("bugs", Json::Arr(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report<'a>(contents: &'a [u8], argv: &'a [String]) -> Report<'a> {
        Report {
            origin: "client",
            kind: "no-answer",
            file: "dir/a b.lean",
            contents: Some(contents),
            argv,
            cwd: "/w",
            lean_path: Some("/lib"),
            toolchain_id: "t",
            deps_fingerprint: "d",
            exit_code: 75,
            reason: "no verdict: test",
            request_id: None,
            check_id: Some(7),
            log: Some("log line\n".into()),
            attach: None,
            extra: &[],
        }
    }

    #[test]
    fn a_bundle_is_written_once_per_content_and_within_its_limits() {
        let dir = std::env::temp_dir().join(format!("lf-bugs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let argv = vec!["dir/a b.lean".to_string()];
        let lim = Limits { per_hour: 2, max_bytes: 1 << 20, keep_contents: true };
        let Filed::New { id, dir: b } = file(&dir, &lim, &report(b"one", &argv)).unwrap() else { panic!() };
        // "20261129T075201Z-123-0001-<hash>": the second, its milliseconds, this process's count
        assert!(id.len() == 16 + 4 + 5 + 1 + 12 && id.starts_with("20") && stamp_ms(&id).is_some(), "{id}");
        let parts: Vec<&str> = id.split('-').collect();
        assert!(parts.len() == 4 && parts[1].len() == 3 && parts[2].len() == 4 && parts[2].parse::<u64>().unwrap() >= 1, "{id}");
        assert_eq!(fs::read(b.join("a_b.lean")).unwrap(), b"one");
        let j = Json::parse(&fs::read_to_string(b.join("bug.json")).unwrap()).unwrap();
        assert_eq!(j.get("exit_code").and_then(Json::as_u64), Some(75));
        assert_eq!(j.get("check_id").and_then(Json::as_u64), Some(7));
        assert_eq!(fs::read_to_string(b.join("server.log")).unwrap(), "log line\n");
        assert_eq!(file(&dir, &lim, &report(b"one", &argv)).unwrap(), Filed::Again { id: id.clone(), dir: b.clone() });
        assert!(matches!(file(&dir, &lim, &report(b"two", &argv)).unwrap(), Filed::New { .. }));
        assert!(matches!(file(&dir, &lim, &report(b"three", &argv)).unwrap(), Filed::Limited(_)));
        let tiny = Limits { per_hour: 100, max_bytes: 10, keep_contents: true };
        assert!(matches!(file(&dir, &tiny, &report(b"four", &argv)).unwrap(), Filed::Limited(_)));
        let l = list(&dir).unwrap();
        let bugs = l.get("bugs").and_then(Json::as_arr).unwrap();
        assert_eq!(bugs.len(), 2);
        assert_eq!(bugs.iter().map(|b| b.get("seen_again").and_then(Json::as_u64).unwrap()).sum::<u64>(), 1);
        assert!(!fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".tmp")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_retention_a_bundle_holds_the_hash_not_the_bytes() {
        let dir = std::env::temp_dir().join(format!("lf-bugs-nr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let argv = vec!["dir/secret.lean".to_string()];
        let lim = Limits { per_hour: 10, max_bytes: 1 << 20, keep_contents: false };
        let Filed::New { dir: b, .. } = file(&dir, &lim, &report(b"theorem secret_text", &argv)).unwrap() else { panic!() };
        assert!(!b.join("secret.lean").exists());
        let j = Json::parse(&fs::read_to_string(b.join("bug.json")).unwrap()).unwrap();
        assert_eq!(j.get("saved_as"), Some(&Json::Null));
        assert_eq!(j.get("content_hash").and_then(Json::as_str), Some(crate::identity::Key::of_contents(b"theorem secret_text").hex().as_str()));
        for e in walk(&b) {
            let bytes = fs::read(&e).unwrap();
            assert!(!bytes.windows(11).any(|w| w == b"secret_text"), "{}", e.display());
        }
        // the same bytes again are recognised by their hash
        assert!(matches!(file(&dir, &lim, &report(b"theorem secret_text", &argv)).unwrap(), Filed::Again { .. }));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn walk(d: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() { out.extend(walk(&p)) } else { out.push(p) }
        }
        out
    }

    #[test]
    fn the_log_keeps_the_last_lines_and_those_of_a_check() {
        for i in 0..300 {
            remember_log(&format!("line {i}: check {} (x.lean): something\n", 1000 + i % 3));
        }
        let g = log_generation();
        remember_log("check 99 (p.lean): internal error: (check 99); this file could not be checked\n");
        assert!(logged_since(99, g) && !logged_since(99, g + 1));
        let text = log_about(&["check 99 ".into()]);
        assert!(text.starts_with("# lines with check 99 \ncheck 99 (p.lean)"), "{text}");
        assert!(text.lines().count() <= 3 + LOG_TAIL);
        assert!(text.contains("line 299: check 1002"));
    }
}
