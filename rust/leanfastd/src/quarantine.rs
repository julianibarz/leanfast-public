//! Files that were stopped for memory (a second time, or as configured), or that crashed or stalled
//! the server, are answered at once for a while (24 h by default, and only by servers of the release
//! that put them there: a fix must not wait a day). Never a file that only timed out (a timeout is no
//! deterministic result of the input: contention changes it) or whose check could not be stopped when
//! cancelled (the server's failing, not the file's): those are checked again. are answered "killed" at once for a while, with the
//! reason and figures they were stopped with. A file that stalled the engine is answered "internal
//! error" at once, by servers of the same release only (`release`): another build may not stall on it.
//!
//! A file is known by the hash of its bytes alone.
//!
//! The table belongs to the scheduler. `STORE/quarantine.json` is written by the writer thread, from
//! the text the scheduler hands it, and read once when a server starts.

use lf_core::cache::StoreLayout;
use lf_core::identity::Key;
use lf_core::json::Json;
use lf_core::platform;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// More entries than this and the oldest goes.
const KEPT: usize = 256;

pub fn file(layout: &StoreLayout) -> PathBuf {
    layout.root.join("quarantine.json")
}

/// Why a file was stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Cancelled as a memory victim: the limit per check, or the process's limits.
    Memory,
    /// The check timeout. No longer added; old entries are dropped when the table is loaded.
    Time,
    /// Its thread was given up because the check did not stop when it was cancelled. No longer
    /// added; old entries of this kind are dropped when the table is loaded.
    Stuck,
    /// It was running when a server crashed, alone or at a second crash (`crate::crashlog`).
    Crash,
    /// Its threads waited on each other and used no processor time for `stall_s` (`crate::sched`).
    Stall,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Memory => "memory",
            Kind::Time => "time",
            Kind::Stuck => "stuck",
            Kind::Crash => "crash",
            Kind::Stall => "stall",
        }
    }

    fn of(name: &str) -> Option<Kind> {
        [Kind::Memory, Kind::Time, Kind::Stuck, Kind::Crash, Kind::Stall].into_iter().find(|k| k.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    /// The file's name in the request that was stopped.
    pub file: String,
    pub at_ms: u64,
    /// Requests answered for this entry by this server.
    pub hits: u64,
    /// The figures it was stopped with, if any.
    pub detail: String,
    /// For `Kind::Stall`: the release of the server it stalled (`release()`); empty otherwise.
    pub release: String,
}

/// This server's build: `LF_RELEASE_VERSION` and `LF_GIT_COMMIT` when the build had them, else the
/// size and modification time of the running executable.
pub fn release() -> &'static str {
    static R: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    R.get_or_init(|| match (option_env!("LF_RELEASE_VERSION"), option_env!("LF_GIT_COMMIT")) {
        (Some(v), c) => format!("{v}+{}", c.unwrap_or("")),
        (None, Some(c)) => c.to_string(),
        (None, None) => {
            use std::os::unix::fs::MetadataExt;
            match fs::metadata("/proc/self/exe").or_else(|_| std::env::current_exe().and_then(fs::metadata)) {
                Ok(m) => format!("exe:{}:{}.{}", m.size(), m.mtime(), m.mtime_nsec()),
                Err(_) => "unknown".into(),
            }
        }
    })
}

impl Entry {
    /// What the client of a later request with the same bytes is told.
    pub fn reason(&self) -> String {
        let at = platform::rfc3339(self.at_ms);
        let why = match self.kind {
            Kind::Memory => format!("this file was stopped for memory at {at}"),
            Kind::Time => format!("this file was stopped for time at {at}"),
            Kind::Stuck => format!("this file did not stop when it was cancelled at {at}"),
            Kind::Crash => format!("this file crashed the server at {at}"),
            Kind::Stall => format!("this file stalled the server at {at}"),
        };
        if self.detail.is_empty() {
            why
        } else {
            format!("{why} ({})", self.detail)
        }
    }
}

pub struct Table {
    entries: HashMap<Key, Entry>,
    keep_ms: u64,
}

impl Table {
    /// `hours` 0: a table that takes nothing in.
    pub fn new(hours: f64) -> Table {
        let keep_ms = if hours.is_finite() && hours > 0.0 { (hours * 3_600_000.0) as u64 } else { 0 };
        Table { entries: HashMap::new(), keep_ms }
    }

    /// The entries of the file that have not run out. A file that is missing or is not a table is an
    /// empty table.
    pub fn load(path: &Path, hours: f64, now_ms: u64) -> Table {
        let mut t = Table::new(hours);
        if t.keep_ms == 0 {
            return t;
        }
        let parsed = fs::read_to_string(path).ok().and_then(|text| Json::parse(&text).ok());
        let rows = parsed.as_ref().and_then(|j| j.get("files")).and_then(Json::as_arr).unwrap_or(&[]);
        for row in rows {
            let entry = || {
                let text = |k: &str| row.get(k).and_then(Json::as_str);
                let key = Key::from_hex(text("hash")?)?;
                let detail = text("detail").unwrap_or("").to_string();
                let kind = Kind::of(text("kind")?)?;
                let release = text("release").unwrap_or("").to_string();
                // An entry belongs to the release it was made with (a new one may well not stop, crash or
                // stall on the file); a timeout or a check that could not be stopped is no reason for
                // one (entries of servers before that made them).
                if release != self::release() || matches!(kind, Kind::Time | Kind::Stuck) {
                    return None;
                }
                Some((key, Entry { kind, file: text("file")?.to_string(), at_ms: row.get("at_ms")?.as_u64()?, hits: 0, detail, release }))
            };
            if let Some((key, e)) = entry() {
                t.entries.insert(key, e);
            }
        }
        t.expire(now_ms);
        t.trim();
        t
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn expire(&mut self, now_ms: u64) {
        let keep = self.keep_ms;
        self.entries.retain(|_, e| now_ms.saturating_sub(e.at_ms) < keep);
    }

    fn trim(&mut self) {
        while self.entries.len() > KEPT {
            let oldest = *self.entries.iter().min_by_key(|(_, e)| e.at_ms).unwrap().0;
            self.entries.remove(&oldest);
        }
    }

    /// Takes the file in; false when it is there already (its first reason stays) or the table takes
    /// nothing.
    pub fn add(&mut self, hash: Key, kind: Kind, file: &str, now_ms: u64) -> bool {
        self.add_with(hash, kind, file, String::new(), now_ms)
    }

    /// As `add`, with the figures the file was stopped with.
    pub fn add_with(&mut self, hash: Key, kind: Kind, file: &str, detail: String, now_ms: u64) -> bool {
        self.expire(now_ms);
        if self.keep_ms == 0 || self.entries.contains_key(&hash) || matches!(kind, Kind::Time | Kind::Stuck) {
            return false;
        }
        let release = release().to_string();
        self.entries.insert(hash, Entry { kind, file: file.to_string(), at_ms: now_ms, hits: 0, detail, release });
        self.trim();
        true
    }

    /// The entry for these bytes, one more hit counted, if it has not run out.
    pub fn hit(&mut self, hash: &Key, now_ms: u64) -> Option<&Entry> {
        if now_ms.saturating_sub(self.entries.get(hash)?.at_ms) >= self.keep_ms {
            self.entries.remove(hash);
            return None;
        }
        let e = self.entries.get_mut(hash)?;
        e.hits += 1;
        Some(e)
    }

    /// Empties the table; how many entries it had.
    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        n
    }

    /// The entries that have not run out, the newest first: the content of the file, and with
    /// `live` also what `status` shows.
    pub fn to_json(&self, now_ms: u64, live: bool) -> Json {
        let mut rows: Vec<(&Key, &Entry)> = self.entries.iter().filter(|(_, e)| now_ms.saturating_sub(e.at_ms) < self.keep_ms).collect();
        rows.sort_by(|a, b| b.1.at_ms.cmp(&a.1.at_ms).then(a.0.cmp(b.0)));
        let rows: Vec<Json> = rows
            .into_iter()
            .map(|(key, e)| {
                let mut j = Json::obj()
                    .with("file", e.file.as_str())
                    .with("kind", e.kind.name())
                    .with("at", platform::rfc3339(e.at_ms))
                    .with("at_ms", e.at_ms)
                    .with("hash", key.hex());
                if !e.detail.is_empty() {
                    j = j.with("detail", e.detail.as_str());
                }
                if !e.release.is_empty() {
                    j = j.with("release", e.release.as_str());
                }
                if live {
                    j.with("left_s", (self.keep_ms - now_ms.saturating_sub(e.at_ms)) / 1000).with("hits", e.hits)
                } else {
                    j
                }
            })
            .collect();
        Json::obj().with("version", 1u64).with("files", rows)
    }
}

/// Writes the table's text through a temporary file in `tmp_dir`. Called on the writer thread.
pub(crate) fn save(text: &str, path: &Path, tmp_dir: &Path) -> std::io::Result<()> {
    let tmp = tmp_dir.join(format!("quarantine-{}", std::process::id()));
    fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn key(n: u64) -> Key {
        Key::of_contents(&n.to_le_bytes())
    }

    #[test]
    fn an_entry_lasts_its_hours_and_the_first_reason_stays() {
        let mut t = Table::new(2.0);
        assert!(t.is_empty() && t.hit(&key(1), 0).is_none());
        assert!(t.add(key(1), Kind::Memory, "a.lean", 1000));
        assert!(!t.add(key(1), Kind::Crash, "b.lean", 2000));
        assert!(t.add(key(2), Kind::Crash, "t.lean", 3000));
        // never for a timeout or a check that could not be stopped
        assert!(!t.add(key(3), Kind::Stuck, "s.lean", 4000) && !t.add(key(4), Kind::Time, "s.lean", 4000));
        assert_eq!(t.hit(&key(1), 5000).unwrap().reason(), "this file was stopped for memory at 1970-01-01T00:00:01.000Z");
        assert_eq!(t.hit(&key(2), 5000).unwrap().reason(), "this file crashed the server at 1970-01-01T00:00:03.000Z");
        assert!(t.hit(&key(3), 5000).is_none() && t.hit(&key(4), 5000).is_none());
        assert_eq!(t.hit(&key(1), 1000 + 2 * HOUR - 1).map(|e| e.hits), Some(2));
        assert!(t.hit(&key(1), 1000 + 2 * HOUR).is_none());
        // Run out, the file can come in again.
        assert!(t.add(key(1), Kind::Crash, "c.lean", 1000 + 2 * HOUR));
        assert_eq!(t.clear(), 2);
        assert!(t.is_empty());
        // 0 hours: nothing comes in.
        let mut off = Table::new(0.0);
        assert!(!off.add(key(1), Kind::Memory, "a.lean", 1000) && off.is_empty());
    }

    #[test]
    fn the_table_survives_the_file_without_what_has_run_out() {
        let dir = std::env::temp_dir().join(format!("lf-quarantine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quarantine.json");
        assert!(Table::load(&path, 1.0, 0).is_empty());

        let mut t = Table::new(1.0);
        t.add(key(1), Kind::Memory, "old.lean", 1000);
        t.add(key(2), Kind::Crash, "new.lean", HOUR);
        t.hit(&key(2), HOUR);
        save(&t.to_json(HOUR, false).to_string(), &path, &dir).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // An hour after the first entry it has run out; hits belong to one server.
        let later = HOUR + 1000;
        let mut back = Table::load(&path, 1.0, later);
        assert!(back.hit(&key(1), later).is_none());
        assert_eq!(back.hit(&key(2), later).cloned(), Some(Entry { kind: Kind::Crash, file: "new.lean".into(), at_ms: HOUR, hits: 1, detail: String::new(), release: release().to_string() }));
        let shown = back.to_json(later, true);
        let row = &shown.get("files").unwrap().as_arr().unwrap()[0];
        assert_eq!((row.get("left_s").unwrap().as_u64(), row.get("hits").unwrap().as_u64()), (Some(3599), Some(1)));
        assert_eq!(row.get("at").unwrap().as_str(), Some("1970-01-01T01:00:00.000Z"));
        // With quarantine off the file is not read; a file that is not a table is an empty one.
        assert!(Table::load(&path, 0.0, later).is_empty());
        fs::write(&path, "{\"files\": [{\"hash\": \"zz\"}, 3]}").unwrap();
        assert!(Table::load(&path, 1.0, 0).is_empty());

        // An entry (here a stall) is kept for servers of the same release only.
        let mut st = Table::new(1.0);
        st.add(key(5), Kind::Stall, "stall.lean", later);
        save(&st.to_json(later, false).to_string(), &path, &dir).unwrap();
        assert_eq!(Table::load(&path, 1.0, later).hit(&key(5), later).map(|e| e.release.as_str()), Some(release()));
        let other = fs::read_to_string(&path).unwrap().replace(release(), "another build");
        fs::write(&path, other).unwrap();
        assert!(Table::load(&path, 1.0, later).is_empty());

        // Entries of a server before for a timeout or for a file it could not stop are not served
        // any more.
        let rel = release();
        let old = format!(
            "{{\"files\": [{{\"hash\": \"{}\", \"kind\": \"stuck\", \"file\": \"s.lean\", \"at_ms\": {later}, \"release\": \"{rel}\"}}, \
             {{\"hash\": \"{}\", \"kind\": \"time\", \"file\": \"t.lean\", \"at_ms\": {later}, \"release\": \"{rel}\"}}, \
             {{\"hash\": \"{}\", \"kind\": \"memory\", \"file\": \"m.lean\", \"at_ms\": {later}, \"release\": \"{rel}\"}}]}}",
            key(6).hex(),
            key(7).hex(),
            key(8).hex()
        );
        fs::write(&path, old).unwrap();
        let mut back = Table::load(&path, 1.0, later);
        assert!(back.hit(&key(6), later).is_none() && back.hit(&key(7), later).is_none() && back.hit(&key(8), later).is_some());

        // More than the table keeps: the oldest go.
        let mut many = Table::new(1.0);
        for i in 0..KEPT as u64 + 10 {
            many.add(key(i), Kind::Memory, "m.lean", i);
        }
        assert_eq!(many.entries.len(), KEPT);
        assert!(many.hit(&key(9), 100).is_none() && many.hit(&key(10), 100).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
