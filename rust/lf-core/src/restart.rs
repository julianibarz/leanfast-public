//! The sign that a server will be back (`marked_ms`). Clients do not need it: they wait for a server
//! for `client_wait_s` in any case.
//!
//! One small file next to the socket and one in the spool directory, written by whoever knows that a
//! new server is coming: the server before it leaves with status 75, its supervisor after a crash.
//! Only the file's modification time counts, so a sign nobody removed does no harm.
//!
//! Next to it, a record of why servers left (`record`, `history`).

use crate::json::Json;
use crate::platform;
use std::fs;
use std::path::{Path, PathBuf};

fn paths(socket: Option<&Path>, spool: Option<&Path>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(s) = socket {
        let mut name = s.as_os_str().to_os_string();
        name.push(".restart");
        v.push(PathBuf::from(name));
    }
    if let Some(d) = spool {
        v.push(d.join("restart"));
    }
    v
}

/// Leaves the sign. A failure is ignored.
pub fn mark(socket: Option<&Path>, spool: Option<&Path>) {
    for p in paths(socket, spool) {
        let _ = fs::write(p, std::process::id().to_string());
    }
}

/// When the newest sign was left, in milliseconds since the epoch.
pub fn marked_ms(socket: Option<&Path>, spool: Option<&Path>) -> Option<u64> {
    paths(socket, spool).iter().filter_map(|p| fs::metadata(p).ok()).map(|m| platform::mtime_ms(&m)).max()
}

pub fn clear(socket: Option<&Path>, spool: Option<&Path>) {
    for p in paths(socket, spool) {
        let _ = fs::remove_file(p);
    }
}

/// How many of the last servers that left on purpose `record` keeps by process id.
const RECENT: usize = 16;

fn record_path(socket: &Path) -> PathBuf {
    let mut name = socket.as_os_str().to_os_string();
    name.push(".restarts");
    PathBuf::from(name)
}

/// Notes why a server leaves for a restart, in `SOCKET.restarts`: a count per cause and the last
/// reason, for the status of the servers after it (a server's own counters end with it). Written
/// only by a server that is leaving, so by one writer at a time. A failure is ignored.
///
/// `checks_cut` is how many running checks the exit cut: an exit that cuts none is an idle restart,
/// counted apart under `cut.idle`; one that cuts some under `cut.cutting`. `None` (the watchdog, which
/// does not know) counts in neither.
pub fn record(socket: &Path, cause: &str, why: &str, checks_cut: Option<u64>) {
    let now = platform::now_ms();
    let before = history(socket);
    let mut counts = Json::obj();
    let mut seen = false;
    for (name, n) in before.get("count").map(Json::members).unwrap_or(&[]) {
        seen |= name == cause;
        counts = counts.with(name, n.as_u64().unwrap_or(0) + u64::from(name == cause));
    }
    if !seen {
        counts = counts.with(cause, 1u64);
    }
    // the process ids of the last servers that left on purpose: a client that sent its request to one
    // of them (`left_on_purpose_since` with `server`) knows it was no crash, whenever it looks
    let cut_before = before.get("cut");
    let cut_n = |k: &str| cut_before.and_then(|c| c.get(k)).and_then(Json::as_u64).unwrap_or(0);
    let cut = Json::obj()
        .with("cutting", cut_n("cutting") + u64::from(checks_cut.is_some_and(|n| n > 0)))
        .with("idle", cut_n("idle") + u64::from(checks_cut == Some(0)));
    let pid = std::process::id() as u64;
    let mut recent: Vec<Json> =
        vec![Json::obj().with("pid", pid).with("t_ms", now).with("cause", cause).with("checks_cut", checks_cut)];
    recent.extend(before.get("recent").and_then(Json::as_arr).unwrap_or(&[]).iter().take(RECENT - 1).cloned());
    let record = Json::obj()
        .with("since_ms", before.get("since_ms").and_then(Json::as_u64).unwrap_or(now))
        .with("count", counts)
        .with("cut", cut)
        .with(
            "last",
            Json::obj().with("t_ms", now).with("cause", cause).with("why", why).with("pid", pid).with("checks_cut", checks_cut),
        )
        .with("recent", Json::from(recent));
    write_record(socket, &record);
}

fn write_record(socket: &Path, record: &Json) {
    let path = record_path(socket);
    let mut tmp = path.clone().into_os_string();
    tmp.push(format!(".{}", std::process::id()));
    if fs::write(&tmp, record.to_string()).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// A server that starts with no sign that it follows one (`marked_ms`: started by hand or by a fresh
/// deployment, not by a restart or a supervisor after a crash) starts a new period of the record: the
/// counts and the last reason of earlier runs on this socket are not this run's. The process ids of
/// the last servers that left on purpose stay, for a client that still waits on one of them.
pub fn new_period(socket: &Path) {
    let before = history(socket);
    if before.members().is_empty() {
        return;
    }
    let recent = before.get("recent").cloned().unwrap_or_else(|| Json::from(Vec::<Json>::new()));
    write_record(socket, &Json::obj().with("since_ms", platform::now_ms()).with("count", Json::obj()).with("recent", recent));
}

/// What `record` has noted for this socket: `{"since_ms", "count": {CAUSE: N}, "cut": {"cutting": N,
/// "idle": N}, "last": {"t_ms", "cause", "why", "checks_cut"}}`, or an empty object.
pub fn history(socket: &Path) -> Json {
    match fs::read_to_string(record_path(socket)).ok().and_then(|t| Json::parse(&t).ok()) {
        Some(j @ Json::Obj(_)) => j,
        _ => Json::obj(),
    }
}

/// Whether a server left on purpose (`record`, or a sign it left with its own process id, `server`)
/// at `since_ms` or later: a request it had was answered "retry", or would have been had its client
/// been in time, and is no sign that the request brings servers down. A crash or the watchdog leaves
/// no record and no sign of the server's own.
pub fn left_on_purpose_since(socket: Option<&Path>, spool: Option<&Path>, since_ms: u64, server: Option<&str>) -> bool {
    let pid = server.and_then(|p| p.split_whitespace().next()).and_then(|p| p.parse::<u64>().ok());
    let recorded = socket.is_some_and(|s| {
        let h = history(s);
        h.get("last").and_then(|l| l.get("t_ms")).and_then(Json::as_u64).is_some_and(|t| t >= since_ms)
            // the server the request went to recorded its leaving, before or after the request was
            // sent (a request sent as it left, through the spool while its socket was gone)
            || pid.is_some_and(|pid| {
                h.get("recent").and_then(Json::as_arr).unwrap_or(&[]).iter().any(|r| r.get("pid").and_then(Json::as_u64) == Some(pid))
            })
    });
    let signed = match (spool, server) {
        (Some(d), Some(pid)) => fs::read_to_string(d.join("restart")).is_ok_and(|p| p.trim() == pid.trim()),
        _ => false,
    };
    recorded || signed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_left_on_purpose_is_told_from_one_that_crashed() {
        let dir = std::env::temp_dir().join(format!("lf-purpose-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (socket, spool) = (dir.join("s"), dir.join("spool"));
        fs::create_dir_all(&spool).unwrap();
        let t0 = platform::now_ms();
        assert!(!left_on_purpose_since(Some(&socket), Some(&spool), t0, Some("123")));
        // a supervisor's sign after a crash carries its own process id
        fs::write(spool.join("restart"), "999").unwrap();
        assert!(!left_on_purpose_since(None, Some(&spool), t0, Some("123")));
        fs::write(spool.join("restart"), "123").unwrap();
        assert!(left_on_purpose_since(None, Some(&spool), t0, Some("123")));
        record(&socket, "memory", "footprint over the abort limit", Some(3));
        assert!(left_on_purpose_since(Some(&socket), None, t0, None));
        // a request sent after the record, to the server that left (the spool, as its socket was gone)
        let me = format!("{} 12345", std::process::id());
        assert!(left_on_purpose_since(Some(&socket), None, platform::now_ms() + 10_000, Some(&me)));
        assert!(!left_on_purpose_since(Some(&socket), None, platform::now_ms() + 10_000, Some("4000000000 1")));
        assert!(!left_on_purpose_since(Some(&socket), None, platform::now_ms() + 10_000, None));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restarts_are_counted_by_cause_across_processes() {
        let dir = std::env::temp_dir().join(format!("lf-restarts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s");
        assert_eq!(history(&socket), Json::obj());
        record(&socket, "idle_memory", "first", Some(0));
        record(&socket, "memory", "second", Some(4));
        record(&socket, "idle_memory", "third", Some(0));
        let h = history(&socket);
        let count = |cause: &str| h.get("count").and_then(|c| c.get(cause)).and_then(Json::as_u64);
        assert_eq!((count("idle_memory"), count("memory"), count("watchdog")), (Some(2), Some(1), None));
        let last = h.get("last").unwrap();
        assert_eq!((last.get("cause").and_then(Json::as_str), last.get("why").and_then(Json::as_str)), (Some("idle_memory"), Some("third")));
        // exits that cut running checks and idle ones are counted apart
        let cut = |k: &str| h.get("cut").and_then(|c| c.get(k)).and_then(Json::as_u64);
        assert_eq!((cut("cutting"), cut("idle")), (Some(1), Some(2)));
        assert_eq!(last.get("checks_cut").and_then(Json::as_u64), Some(0));
        let recent = h.get("recent").and_then(Json::as_arr).unwrap();
        assert_eq!(recent.iter().map(|r| r.get("checks_cut").and_then(Json::as_u64).unwrap()).collect::<Vec<_>>(), vec![0, 4, 0]);
        assert!(h.get("since_ms").and_then(Json::as_u64).unwrap() <= last.get("t_ms").and_then(Json::as_u64).unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // A file that is not a record counts as none.
        fs::write(dir.join("s.restarts"), "[1").unwrap();
        record(&socket, "watchdog", "fourth", None);
        assert_eq!(history(&socket).get("count").unwrap().members().len(), 1);
        // a clean start begins a new period: no counts, no last reason, the servers that left kept
        let t = platform::now_ms();
        new_period(&socket);
        let h = history(&socket);
        assert_eq!(h.get("count").unwrap().members().len(), 0);
        assert!(h.get("last").is_none());
        assert!(h.get("since_ms").and_then(Json::as_u64).unwrap() >= t);
        assert_eq!(h.get("recent").and_then(Json::as_arr).unwrap().len(), 1);
        assert!(left_on_purpose_since(Some(&socket), None, t + 10_000, Some(&std::process::id().to_string())));
        assert!(!left_on_purpose_since(Some(&socket), None, t, None));
        record(&socket, "memory", "fifth", Some(1));
        assert_eq!(history(&socket).get("count").and_then(|c| c.get("memory")).and_then(Json::as_u64), Some(1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sign_is_seen_until_it_is_cleared() {
        let dir = std::env::temp_dir().join(format!("lf-restart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("spool")).unwrap();
        let (socket, spool) = (dir.join("s"), dir.join("spool"));
        assert_eq!(marked_ms(Some(&socket), Some(&spool)), None);
        let before = platform::now_ms();
        mark(Some(&socket), Some(&spool));
        assert!(dir.join("s.restart").exists() && spool.join("restart").exists());
        // File times may be coarser than the clock.
        for seen in [marked_ms(Some(&socket), None), marked_ms(None, Some(&spool))] {
            assert!(seen.unwrap() + 2000 >= before && seen.unwrap() <= platform::now_ms() + 2000);
        }
        // A spool directory that does not exist is no obstacle.
        mark(Some(&socket), Some(&dir.join("missing")));
        clear(Some(&socket), Some(&spool));
        assert_eq!(marked_ms(Some(&socket), Some(&spool)), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
