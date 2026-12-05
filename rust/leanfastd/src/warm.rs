//! Warm-up after a start: the imports that recent checks needed are loaded before a client asks.
//!
//! While it runs, the server notes for every check the engine answered the file's header, its
//! working directory and its `LEAN*` environment, and keeps the most recently used of these in
//! `STORE/warm.json`. The next server replays the most used ones, one at a time, as checks of a file
//! that holds nothing but the header. The engine builds what it shares between checks from the first
//! full import, so the order follows the use.
//!
//! A header is replayed with what is on disk now: the search path of its last use without the
//! directories that are gone. What matters is the large part that every such check loads (the
//! library under the static roots); an overlay directory or a project that changed since makes the
//! replay less useful, never wrong, because the engine keys what it keeps by what it reads.
//!
//! The table belongs to the writer thread, which is also the only one that writes the file. The
//! warm-up runs on a thread of its own in the position of a client: it hands each header to the
//! scheduler like a request and waits for the answer, which it gives to nobody.

use crate::sched::{Answer, Event, OutcomeKind, Slot};
use crate::server::Shared;
use lf_core::cache::StoreLayout;
use lf_core::identity::{Deps, Identity};
use lf_core::json::Json;
use lf_core::verdict::AnswerPath;
use lf_core::CheckRequest;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The file name of a warm-up check.
pub const FILE_NAME: &str = "_leanfast_warm.lean";
/// Headers kept in the file.
const KEPT: usize = 16;
/// A longer header is not noted.
const MAX_HEADER: usize = 16 << 10;
/// The file is written at most this often while checks keep arriving.
pub(crate) const WRITE_EVERY: Duration = Duration::from_secs(2);

pub(crate) fn file(layout: &StoreLayout) -> PathBuf {
    layout.root.join("warm.json")
}

/// The lines of a Lean file that decide what it imports: `module`, `prelude` and import lines up to
/// the first line that is anything else, without comments and blank lines, so that files with the
/// same imports give the same text.
///
/// This follows Lean's header syntax only roughly. An import statement spread over several lines ends
/// the header early, and an import on the line where a block comment ends is not seen; the worst
/// outcome is a header that imports less than the file did, or one that does not parse and is warmed
/// in no time.
pub fn header_of(contents: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(contents).ok()?;
    let mut out = String::new();
    let mut depth = 0usize;
    for line in text.lines() {
        let mut rest = line.trim();
        if depth == 0 {
            if rest.is_empty() || rest.starts_with("--") {
                continue;
            }
            if rest.starts_with("/--") || rest.starts_with("/-!") {
                break;
            }
            if !rest.starts_with("/-") {
                let first = rest.split_whitespace().next();
                let after_modifiers = rest.split_whitespace().find(|w| !matches!(*w, "public" | "private" | "meta"));
                let kept = matches!(first, Some("module" | "prelude")) || after_modifiers == Some("import");
                if !kept {
                    break;
                }
                let code = rest.split("--").next().unwrap_or(rest).trim_end();
                out.push_str(code);
                out.push('\n');
                if out.len() > MAX_HEADER {
                    return None;
                }
                continue;
            }
        }
        // Inside a block comment, or at the start of one: only its nesting counts.
        while !rest.is_empty() {
            if let Some(r) = rest.strip_prefix("/-") {
                depth += 1;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("-/") {
                depth = depth.saturating_sub(1);
                rest = r;
            } else {
                let mut chars = rest.chars();
                chars.next();
                rest = chars.as_str();
            }
        }
    }
    Some(out)
}

/// One header as it was last used.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub header: String,
    pub cwd: String,
    /// The `LEAN*` environment of the last check with this header, sorted by name.
    pub env: Vec<(String, String)>,
    pub uses: u64,
    pub last_ms: u64,
    /// The working directory and `LEAN_PATH` of the last few distinct uses, the newest first: a
    /// header is replayed with the newest whose directories are all still there (`request_of`).
    pub places: Vec<(String, String)>,
}

/// How many places of use an entry keeps.
const PLACES: usize = 4;

impl Entry {
    /// Two uses are of the same entry when the header and the environment other than `LEAN_PATH`
    /// agree: the search path is a different string for every overlay directory, and the uses of a
    /// header add up across them.
    fn same(&self, other: &Entry) -> bool {
        let env = |e: &Entry| e.env.iter().filter(|(k, _)| k != "LEAN_PATH").cloned().collect::<Vec<_>>();
        self.header == other.header && env(self) == env(other)
    }

    fn to_json(&self) -> Json {
        let env = self.env.iter().fold(Json::obj(), |j, (k, v)| j.with(k, v.as_str()));
        Json::obj()
            .with("header", self.header.as_str())
            .with("cwd", self.cwd.as_str())
            .with("env", env)
            .with("uses", self.uses)
            .with("last_ms", self.last_ms)
            .with("places", self.places.iter().map(|(c, p)| Json::from(vec![Json::from(c.as_str()), Json::from(p.as_str())])).collect::<Vec<Json>>())
    }

    fn from_json(j: &Json) -> Option<Entry> {
        let text = |k: &str| j.get(k).and_then(Json::as_str).map(str::to_string);
        let mut env = Vec::new();
        for (k, v) in j.get("env")?.members() {
            env.push((k.clone(), v.as_str()?.to_string()));
        }
        env.sort();
        let cwd = text("cwd")?;
        let mut places: Vec<(String, String)> = j
            .get("places")
            .and_then(Json::as_arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| {
                let p = p.as_arr()?;
                Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))
            })
            .collect();
        if places.is_empty() {
            // a table written before places were kept: the last use
            places.push((cwd.clone(), lean_path_of(&env)));
        }
        places.truncate(PLACES);
        Some(Entry { header: text("header")?, cwd, env, uses: j.get("uses")?.as_u64()?, last_ms: j.get("last_ms")?.as_u64()?, places })
    }
}

/// What a check that the engine answered adds to the table.
pub(crate) fn entry_of(req: &CheckRequest) -> Option<Entry> {
    let mut env: Vec<(String, String)> = req.env.iter().filter(|(k, _)| k.starts_with("LEAN")).cloned().collect();
    env.sort();
    let places = vec![(req.cwd.clone(), lean_path_of(&env))];
    Some(Entry { header: header_of(&req.contents)?, cwd: req.cwd.clone(), env, uses: 1, last_ms: 0, places })
}

fn lean_path_of(env: &[(String, String)]) -> String {
    env.iter().find(|(k, _)| k == "LEAN_PATH").map_or(String::new(), |(_, v)| v.clone())
}

/// The request that replays `e` now, with the newest of its places of use whose directories are all
/// still there: its working directory, and every entry of its search path (relative ones from that
/// directory). A place whose working directory is gone but whose search path is all absolute and there
/// is replayed in `elsewhere`.
///
/// When no place is whole, the newest place that keeps any directory is replayed with the directories
/// it keeps, and the second value counts those it lost. A swarm's checks run in working directories
/// that go away and put their own build directory on the search path, so at the next start every place
/// misses one; the library that the header mostly imports is still there. A header whose module was in
/// a lost directory fails to import, quickly, and is counted as not warmed. None when no place keeps
/// anything.
fn request_of(e: &Entry, elsewhere: &Path) -> Option<(CheckRequest, usize)> {
    // Per place: the working directory to use, the roots still there, and how many are gone.
    let places: Vec<(String, Vec<&str>, usize)> = e
        .places
        .iter()
        .map(|(cwd, lean_path)| {
            let was = Path::new(cwd);
            let cwd_there = was.is_dir();
            let roots: Vec<&str> = lean_path.split(':').filter(|r| !r.is_empty()).collect();
            let kept: Vec<&str> = roots.iter().copied().filter(|r| (Path::new(r).is_absolute() || cwd_there) && was.join(r).is_dir()).collect();
            let cwd = if cwd_there { cwd.clone() } else { elsewhere.to_string_lossy().into_owned() };
            let lost = roots.len() - kept.len();
            (cwd, kept, lost)
        })
        .collect();
    let (cwd, kept, lost) = places.iter().find(|p| p.2 == 0).or_else(|| places.iter().find(|p| !p.1.is_empty()))?;
    let lean_path = kept.join(":");
    let mut env: Vec<(String, String)> = e.env.iter().filter(|(k, _)| k != "LEAN_PATH").cloned().collect();
    if !lean_path.is_empty() {
        env.push(("LEAN_PATH".to_string(), lean_path));
        env.sort();
    }
    let req = CheckRequest { id: 0, file_name: FILE_NAME.to_string(), contents: e.header.clone().into_bytes(), main_module: None, cwd: cwd.clone(), env, options: Vec::new() };
    Some((req, *lost))
}

/// The headers of `STORE/warm.json`.
#[derive(Default)]
pub struct Table {
    entries: Vec<Entry>,
    /// Changed since the file was written.
    pub(crate) dirty: bool,
}

impl Table {
    /// A file that is missing or is not a table is an empty table.
    pub fn load(path: &Path) -> Table {
        let parsed = fs::read_to_string(path).ok().and_then(|t| Json::parse(&t).ok());
        let rows = parsed.as_ref().and_then(|j| j.get("headers")).and_then(Json::as_arr).unwrap_or(&[]);
        let mut entries: Vec<Entry> = rows.iter().filter_map(Entry::from_json).collect();
        entries.truncate(KEPT);
        Table { entries, dirty: false }
    }

    pub(crate) fn note(&mut self, mut used: Entry, now_ms: u64) {
        used.last_ms = now_ms;
        match self.entries.iter_mut().find(|e| e.same(&used)) {
            Some(e) => {
                used.uses = e.uses + 1;
                let mut places = std::mem::take(&mut used.places);
                places.extend(e.places.iter().filter(|p| !places.contains(p)).cloned().collect::<Vec<_>>());
                places.truncate(PLACES);
                used.places = places;
                *e = used;
            }
            None => {
                if self.entries.len() >= KEPT {
                    let oldest = (0..self.entries.len()).min_by_key(|i| self.entries[*i].last_ms).unwrap();
                    self.entries.swap_remove(oldest);
                }
                self.entries.push(used);
            }
        }
        self.dirty = true;
    }

    /// The `n` most used headers, the most used first.
    pub fn most_used(&self, n: usize) -> Vec<Entry> {
        let mut v = self.entries.clone();
        v.sort_by(|a, b| b.uses.cmp(&a.uses).then(b.last_ms.cmp(&a.last_ms)));
        v.truncate(n);
        v
    }

    /// Writes the file through a temporary one in `tmp_dir`.
    pub(crate) fn save(&mut self, path: &Path, tmp_dir: &Path) -> std::io::Result<()> {
        self.dirty = false;
        let rows: Vec<Json> = self.entries.iter().map(Entry::to_json).collect();
        let text = Json::obj().with("version", 1u64).with("headers", rows).to_string();
        let tmp = tmp_dir.join(format!("warm-{}", std::process::id()));
        fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, path)).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

/// The warm-up as `status` shows it.
#[derive(Default)]
pub(crate) struct Stats {
    pub headers: AtomicU64,
    pub done: AtomicU64,
    pub skipped: AtomicU64,
    /// Of `skipped`: not run, their directories gone.
    pub gone: AtomicU64,
    pub ms: AtomicU64,
    pub running: AtomicBool,
}

impl Stats {
    pub fn to_json(&self) -> Json {
        let (headers, done, skipped) = (self.headers.load(SeqCst), self.done.load(SeqCst), self.skipped.load(SeqCst));
        Json::obj()
            .with("headers", headers)
            .with("done", done)
            .with("skipped", skipped)
            .with("gone", self.gone.load(SeqCst))
            .with("pending", headers.saturating_sub(done + skipped))
            .with("running", self.running.load(SeqCst))
            .with("ms", self.ms.load(SeqCst))
    }
}

/// The reason with which the scheduler turns a warm-up check away while the machine's capacity level
/// is critical; the warm-up ends on it.
pub(crate) const CRITICAL: &str = "the machine's capacity level is critical";

/// What became of one header.
enum Did {
    /// `lost`: directories of the search path left out, gone.
    Warmed { ms: f64, lost: usize },
    Skipped(String),
    /// Its directories are gone: not run.
    Gone(String),
    /// Nothing more is warmed.
    Ended(String),
}

fn warm_one(shared: &Arc<Shared>, e: &Entry) -> Did {
    let cfg = &shared.cfg;
    let Some((req, lost)) = request_of(e, &shared.layout.root) else {
        let n = e.places.len();
        return Did::Gone(format!(
            "every directory of the search path is gone at {}",
            if n == 1 { "its place of use".to_string() } else { format!("each of its {n} places of use") }
        ));
    };
    let identity_env = match cfg.admit_env(&req.cwd, &req.env) {
        Ok(env) => env,
        Err(why) => return Did::Skipped(why),
    };
    let argv = [FILE_NAME.to_string()];
    // Nothing is stored under this key; it is only the check's name in the in-flight table.
    let key = Identity {
        contents: &req.contents,
        argv: &argv,
        main_module: None,
        env: &identity_env,
        toolchain_id: &cfg.toolchain_id,
        generation: &cfg.deps_fingerprint,
        deps: Deps::Unknown { cwd: &req.cwd, lean_path: req.env_var("LEAN_PATH").unwrap_or("") },
        engine_id: cfg.effective_engine_id(),
    }
    .key();
    // Its result is not used: the point is that the first check with this search path finds the
    // content hashes remembered.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.engine.dependency_fingerprint(&req)));
    let slot = Arc::new(Slot::new(""));
    let t0 = Instant::now();
    shared.warm.running.store(true, SeqCst);
    shared.sched.push(Event::Submit { key, req, slot: slot.clone(), cacheable: false, deps: None, warm: true, suspect: false });
    let answer: &Answer = loop {
        if let Some(a) = slot.reply.wait(Some(Duration::from_millis(200))) {
            break a;
        }
        if shared.stopped.load(SeqCst) {
            shared.warm.running.store(false, SeqCst);
            return Did::Ended("the server has stopped".into());
        }
    };
    shared.warm.running.store(false, SeqCst);
    let o = &answer.outcome;
    match o.kind {
        OutcomeKind::Verdict if o.exit_code == 0 => Did::Warmed { ms: t0.elapsed().as_secs_f64() * 1000.0, lost },
        // A module of a directory that is gone, most likely: nothing of this header was loaded.
        OutcomeKind::Verdict => {
            let output = String::from_utf8_lossy(&o.stdout);
            let said: String = output.lines().next().unwrap_or("no output").chars().take(200).collect();
            let without = if lost > 0 { format!(" (replayed without {lost} gone director{} of its search path)", if lost == 1 { "y" } else { "ies" }) } else { String::new() };
            Did::Skipped(format!("the engine answered with exit code {}: {said}{without}", o.exit_code))
        }
        OutcomeKind::Retry => Did::Ended(o.reason.clone()),
        _ if o.path == AnswerPath::Capacity || o.reason == CRITICAL => Did::Ended(CRITICAL.into()),
        _ if shared.stopping.load(SeqCst) => Did::Ended(o.reason.clone()),
        _ => Did::Skipped(o.reason.clone()),
    }
}

/// Body of the warm-up thread.
pub(crate) fn warm_main(shared: Arc<Shared>, entries: Vec<Entry>) {
    let stats = &shared.warm;
    let of = entries.len();
    for (i, e) in entries.iter().enumerate() {
        let n = i + 1;
        let outcome = if shared.stopping.load(SeqCst) || shared.restarting.load(SeqCst) {
            Did::Ended("the server is stopping".into())
        } else {
            warm_one(&shared, e)
        };
        match outcome {
            Did::Warmed { ms, lost } => {
                stats.done.fetch_add(1, SeqCst);
                stats.ms.fetch_add(ms as u64, SeqCst);
                let without = if lost > 0 { format!(", without {lost} gone director{} of its search path", if lost == 1 { "y" } else { "ies" }) } else { String::new() };
                shared.log(format!("warmed header {n} of {of} in {ms:.0} ms{without}"));
            }
            Did::Skipped(why) => {
                stats.skipped.fetch_add(1, SeqCst);
                shared.log(format!("header {n} of {of} not warmed: {why}"));
            }
            Did::Gone(why) => {
                stats.skipped.fetch_add(1, SeqCst);
                stats.gone.fetch_add(1, SeqCst);
                shared.log(format!("header {n} of {of} skipped: {why}"));
            }
            Did::Ended(why) => {
                stats.skipped.fetch_add((of - i) as u64, SeqCst);
                // the warm-up's end, not a cause: a server that leaves says why in its own line
                if shared.stopping.load(SeqCst) || shared.restarting.load(SeqCst) {
                    shared.log(format!("warm-up stopped at header {n} of {of}, as the server leaves"));
                } else {
                    shared.log(format!("warm-up stopped at header {n} of {of}: {why}"));
                }
                break;
            }
        }
    }
    let (done, ms) = (stats.done.load(SeqCst), stats.ms.load(SeqCst));
    if of > 0 {
        shared.log(format!("warm-up over: {done} of {of} headers in {ms} ms"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_is_the_import_lines_without_comments() {
        let h = |t: &str| header_of(t.as_bytes()).unwrap();
        assert_eq!(h("import A\nimport B.C\n\ntheorem t : True := trivial\nimport D\n"), "import A\nimport B.C\n");
        // Comments, blank lines and trailing spaces do not tell two headers apart.
        let same = "-- a file\n/- with\n  import Hidden\n  /- nested -/ still a comment\n-/\n\n  import A  -- why\nimport B.C   \n#eval 1\n";
        assert_eq!(h(same), "import A\nimport B.C\n");
        // The module system's lines.
        let module = "module\n\npublic import A\nmeta import B\npublic meta import C\nimport all D\nprivate import E\n\npublic def x := 1\n";
        assert_eq!(h(module), "module\npublic import A\nmeta import B\npublic meta import C\nimport all D\nprivate import E\n");
        assert_eq!(h("prelude\nimport Init.Core\nset_option autoImplicit false\n"), "prelude\nimport Init.Core\n");
        // What ends a header: a declaration, a doc comment, a module doc.
        assert_eq!(h("import A\n/-- doc -/\ndef x := 1\n"), "import A\n");
        assert_eq!(h("import A\n/-! # Title -/\nimport B\n"), "import A\n");
        assert_eq!(h("public def x := 1\nimport A\n"), "");
        assert_eq!(h("#eval 1\n"), "");
        assert_eq!(h(""), "");
        assert_eq!(h("import A\r\nimport B\r\n"), "import A\nimport B\n");
        // Not text, or longer than a header is: not noted.
        assert_eq!(header_of(&[b'i', 0xff, 0xfe]), None);
        assert_eq!(header_of("import A\n".repeat(MAX_HEADER).as_bytes()), None);
    }

    fn used(header: &str, lean_path: &str) -> Entry {
        let env = vec![("LEAN_ABORT_ON_PANIC".to_string(), "1".to_string()), ("LEAN_PATH".to_string(), lean_path.to_string())];
        let cwd = format!("/w/{lean_path}");
        Entry { header: header.into(), places: vec![(cwd.clone(), lean_path.to_string())], cwd, env, uses: 1, last_ms: 0 }
    }

    #[test]
    fn the_table_counts_uses_keeps_the_newest_and_survives_the_file() {
        let dir = std::env::temp_dir().join(format!("lf-warm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("warm.json");
        assert!(Table::load(&file).most_used(9).is_empty());

        let mut t = Table::default();
        t.note(used("import A\n", "/overlay-1:/lib"), 10);
        t.note(used("import B\n", "/lib"), 20);
        // The same header through another search path: one entry, and its last use is what is kept.
        t.note(used("import A\n", "/overlay-2:/lib"), 30);
        // Another variable: another entry.
        let mut other_env = used("import A\n", "/lib");
        other_env.env[0].1 = "0".into();
        t.note(other_env, 40);
        let top = t.most_used(2);
        assert_eq!((top[0].header.as_str(), top[0].uses, top[0].last_ms, top[0].cwd.as_str()), ("import A\n", 2, 30, "/w//overlay-2:/lib"));
        // both places of use are kept, the newest first
        let places: Vec<&str> = top[0].places.iter().map(|p| p.1.as_str()).collect();
        assert_eq!(places, ["/overlay-2:/lib", "/overlay-1:/lib"]);
        assert_eq!((top[1].uses, top[1].last_ms), (1, 40));
        assert_eq!(t.most_used(99).len(), 3);

        assert!(t.dirty);
        t.save(&file, &dir).unwrap();
        assert!(!t.dirty);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(Table::load(&file).most_used(99), t.most_used(99));

        // More than the table keeps: the one used longest ago goes, whatever its count.
        for i in 0..KEPT as u64 {
            t.note(used(&format!("import M{i}\n"), "/lib"), 100 + i);
        }
        let all = t.most_used(99);
        assert_eq!(all.len(), KEPT);
        assert!(all.iter().all(|e| e.header.starts_with("import M")));
        fs::write(&file, "{\"headers\": [{\"header\": 1}, 7]").unwrap();
        assert!(Table::load(&file).most_used(9).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_header_is_replayed_at_the_newest_place_whose_directories_are_all_there_else_with_what_is_left() {
        let dir = std::env::temp_dir().join(format!("lf-warm-replay-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        for d in ["work/rel", "lib", "elsewhere", "old/rel"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("file"), "").unwrap();
        let env = vec![("LEAN_OPTS".to_string(), "x".to_string()), ("LEAN_PATH".to_string(), "unused".to_string())];
        let place = |cwd: &str, lp: String| (path(cwd), lp);
        let mut e = Entry {
            header: "import A\n".into(),
            cwd: path("work"),
            env,
            uses: 3,
            last_ms: 0,
            places: vec![
                // the newest: an overlay directory that is gone
                place("work", format!("{}:rel:{}", path("overlay"), path("lib"))),
                // a root that is a file, not a directory
                place("work", format!("{}:{}", path("file"), path("lib"))),
                place("work", format!("rel::{}", path("lib"))),
                place("old", format!("rel:{}", path("lib"))),
            ],
        };
        let elsewhere = dir.join("elsewhere");

        let (r, lost) = request_of(&e, &elsewhere).unwrap();
        assert_eq!(lost, 0);
        assert_eq!((r.file_name.as_str(), r.contents.as_slice(), r.main_module.as_deref(), r.cwd.as_str()), (FILE_NAME, &b"import A\n"[..], None, path("work").as_str()));
        assert_eq!(r.env, [("LEAN_OPTS".to_string(), "x".to_string()), ("LEAN_PATH".to_string(), format!("rel:{}", path("lib")))]);
        // The working directory of those is gone, and their relative roots with it: the older place.
        fs::remove_dir_all(dir.join("work")).unwrap();
        let (r, lost) = request_of(&e, &elsewhere).unwrap();
        assert_eq!(lost, 0);
        assert_eq!((r.cwd.as_str(), r.env_var("LEAN_PATH")), (path("old").as_str(), Some(format!("rel:{}", path("lib")).as_str())));
        // A place whose directory is gone but whose search path is absolute and there: elsewhere.
        e.places.push(place("no-such", path("lib")));
        fs::remove_dir_all(dir.join("old")).unwrap();
        let (r, lost) = request_of(&e, &elsewhere).unwrap();
        assert_eq!(lost, 0);
        assert_eq!((r.cwd.as_str(), r.env_var("LEAN_PATH")), (path("elsewhere").as_str(), Some(path("lib").as_str())));
        // No place is whole: the newest that keeps a directory, without those that are gone.
        let whole = e.places.pop().unwrap();
        let (r, lost) = request_of(&e, &elsewhere).unwrap();
        assert_eq!((r.cwd.as_str(), r.env_var("LEAN_PATH"), lost), (path("elsewhere").as_str(), Some(path("lib").as_str()), 2));
        e.places.push(whole);
        // Nothing left: not replayed.
        fs::remove_dir_all(dir.join("lib")).unwrap();
        assert!(request_of(&e, &elsewhere).is_none());
        // No search path at all: replayed where it was used, if that is there.
        e.places = vec![place("elsewhere", String::new())];
        let (r, lost) = request_of(&e, &elsewhere).unwrap();
        assert_eq!(lost, 0);
        assert_eq!(r.env, [("LEAN_OPTS".to_string(), "x".to_string())]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_table_without_places_replays_its_last_use() {
        let j = Json::parse(r#"{"header":"import A\n","cwd":"/w","env":{"LEAN_PATH":"/lib"},"uses":2,"last_ms":5}"#).unwrap();
        let e = Entry::from_json(&j).unwrap();
        assert_eq!(e.places, [("/w".to_string(), "/lib".to_string())]);
    }
}
