//! Keeps the whole store within its limits: a size budget shared by the result cache (`objects/`) and
//! the engine's own files (`commands/`), and a maximum time without use.
//!
//! The result cache has an index in memory. The engine's files do not: the server never sees the engine
//! use them, and there can be a million. They are walked instead, a few hundred directory entries at a
//! time with pauses in between, and all that is remembered of a walk is the total and how many bytes
//! there are of each age. From those figures an eviction plan follows ("everything older than T, and so
//! many bytes of what is a little younger"), which the next walk carries out.
//!
//! Everything here belongs to the one thread that owns the [`StoreWriter`]. A file is never touched
//! while it is younger than a few minutes, so a writer that creates a temporary file and renames it
//! into place is never disturbed; Lean's own `NAME.tmp.<pid>` goes after a minute when that process
//! is not a live server (`may_be_server`).

use crate::cache::{charged, StoreStats, StoreWriter};
use crate::platform;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Instant;

pub const BUCKETS: usize = 72;

/// Age classes for the eviction plan. Class 0 is "under a minute"; each further class is 2^(1/4) times
/// as wide as the one before, so the last one starts at about four months.
pub struct AgeScale {
    /// Lower bound of each class in milliseconds.
    floor_ms: [u64; BUCKETS],
}

impl Default for AgeScale {
    fn default() -> Self {
        let mut floor_ms = [0u64; BUCKETS];
        for (i, f) in floor_ms.iter_mut().enumerate().skip(1) {
            *f = (60_000.0 * 2f64.powf((i - 1) as f64 / 4.0)).round() as u64;
        }
        AgeScale { floor_ms }
    }
}

impl AgeScale {
    pub fn bucket(&self, age_ms: u64) -> usize {
        self.floor_ms.partition_point(|f| *f <= age_ms) - 1
    }

    pub fn floor_ms(&self, bucket: usize) -> u64 {
        self.floor_ms[bucket]
    }

    /// Chooses what to delete so that at least `need` bytes go, oldest first, given the bytes of each
    /// age class at `ref_ms`.
    pub fn plan(&self, bytes: &[u64; BUCKETS], ref_ms: u64, need: u64) -> Plan {
        let mut older = 0u64;
        for b in (0..BUCKETS).rev() {
            if older + bytes[b] >= need {
                let full_before_ms = if b + 1 < BUCKETS { ref_ms.saturating_sub(self.floor_ms[b + 1]) } else { 0 };
                return Plan { full_before_ms, part_before_ms: ref_ms.saturating_sub(self.floor_ms[b]), quota: need - older };
            }
            older += bytes[b];
        }
        Plan { full_before_ms: ref_ms, part_before_ms: ref_ms, quota: 0 }
    }
}

/// An eviction: delete everything last used at or before `full_before_ms`, and of what was last used
/// after that and at or before `part_before_ms`, `quota` bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub full_before_ms: u64,
    pub part_before_ms: u64,
    pub quota: u64,
}

/// What one walk of a directory tree found and did.
#[derive(Clone)]
pub struct Totals {
    /// The walk's notion of "now": ages are measured from here.
    pub ref_ms: u64,
    /// Files left in place and their size.
    pub files: u64,
    pub bytes: u64,
    /// Of those, the bytes old enough to be deleted, by age class.
    pub deletable: [u64; BUCKETS],
    pub expired: u64,
    pub evicted: u64,
    pub evicted_bytes: u64,
    pub tmp_removed: u64,
    pub errors: u64,
}

impl Totals {
    fn new(ref_ms: u64) -> Self {
        Totals { ref_ms, files: 0, bytes: 0, deletable: [0; BUCKETS], expired: 0, evicted: 0, evicted_bytes: 0, tmp_removed: 0, errors: 0 }
    }
}

struct Rules {
    /// Files modified before this are expired; 0: no age limit.
    expire_before_ms: u64,
    /// Files younger than this are never touched.
    min_age_ms: u64,
    /// A temporary file this old was left behind by a writer that died.
    tmp_stale_ms: u64,
    plan: Plan,
}

/// Subdirectories deeper than this are not entered.
const MAX_DEPTH: usize = 4;

/// An incremental walk over a directory tree of small files.
struct TreeWalk {
    root: PathBuf,
    /// Open directories, the root first. Empty: no walk under way.
    stack: Vec<fs::ReadDir>,
    rules: Rules,
    acc: Totals,
    quota: u64,
    scale: AgeScale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tmp {
    /// The engine's `NAME.tmp<tag>`: `<digits>`, or `<pid>_<ns>_<n>` (and before that `<pid>.<ns>.<n>`).
    Engine,
    /// Lean's own `NAME.tmp.<pid>` (`CompactedRegion.save`).
    Lean(u32),
}

/// Whether `name` is a file being written, to be renamed when complete, and whose.
fn tmp_kind(name: &std::ffi::OsStr) -> Option<Tmp> {
    let name = name.to_str()?;
    let (_, rest) = name.rsplit_once(".tmp")?;
    if let Some(pid) = rest.strip_prefix('.') {
        return if pid.bytes().all(|b| b.is_ascii_digit()) { pid.parse().ok().map(Tmp::Lean) } else { None };
    }
    let tag = rest.bytes().all(|b| b.is_ascii_digit() || b == b'_' || b == b'.');
    let ext = name.rsplit_once('.').is_some_and(|(_, ext)| ext.starts_with("tmp"));
    (ext || tag).then_some(Tmp::Engine)
}

/// Lean's temporary file of a process that is not a live server of this store is removed this old.
const LEAN_TMP_STALE_MS: u64 = 60_000;

/// Whether `pid` may be a server of this store writing: this process, or a live one that runs the
/// same executable. Elsewhere than Linux: any live process.
fn may_be_server(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if !platform::process_exists(pid as i32) {
        return false;
    }
    if !cfg!(target_os = "linux") {
        return true;
    }
    match (fs::read_link(format!("/proc/{pid}/exe")), fs::read_link("/proc/self/exe")) {
        (Ok(theirs), Ok(ours)) => theirs == ours,
        // not ours to read: another user's process
        _ => false,
    }
}

impl TreeWalk {
    fn new(root: PathBuf) -> Self {
        let rules = Rules { expire_before_ms: 0, min_age_ms: 0, tmp_stale_ms: 0, plan: Plan::default() };
        TreeWalk { root, stack: Vec::new(), rules, acc: Totals::new(0), quota: 0, scale: AgeScale::default() }
    }

    fn active(&self) -> bool {
        !self.stack.is_empty()
    }

    /// Starts a walk. Returns false, with empty totals, when there is no tree.
    fn start(&mut self, rules: Rules, now_ms: u64) -> bool {
        self.quota = rules.plan.quota;
        self.rules = rules;
        self.acc = Totals::new(now_ms);
        self.stack.clear();
        if let Ok(rd) = fs::read_dir(&self.root) {
            self.stack.push(rd);
        }
        self.active()
    }

    /// Looks at up to `max` directory entries. Returns true when the walk is complete.
    fn step(&mut self, max: usize) -> bool {
        for _ in 0..max {
            let Some(dir) = self.stack.last_mut() else { return true };
            let entry = match dir.next() {
                None => {
                    self.stack.pop();
                    continue;
                }
                Some(Err(_)) => {
                    self.acc.errors += 1;
                    continue;
                }
                Some(Ok(e)) => e,
            };
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if self.stack.len() < MAX_DEPTH {
                    match fs::read_dir(entry.path()) {
                        Ok(rd) => self.stack.push(rd),
                        Err(_) => self.acc.errors += 1,
                    }
                }
            } else if kind.is_file() {
                // A file that disappeared since it was listed is the engine's or our own doing.
                if let Ok(meta) = entry.metadata() {
                    self.file(&entry, &meta);
                }
            }
        }
        !self.active()
    }

    fn file(&mut self, entry: &fs::DirEntry, meta: &fs::Metadata) {
        enum Why {
            Tmp,
            Expired,
            Evicted,
        }
        let size = charged(meta.len());
        // The engine reads its files without telling the server. On a `relatime` volume (Linux's
        // default) a read moves the access time when it was not later than the modification time or
        // is a day old, so the later of the two is the last use to within a day. With `noatime` it
        // is the last write.
        let kind = tmp_kind(&entry.file_name());
        let tmp = kind.is_some();
        let used = if tmp { platform::mtime_ms(meta) } else { platform::mtime_ms(meta).max(platform::atime_ms(meta)) };
        let age = self.acc.ref_ms.saturating_sub(used);
        let r = &self.rules;
        let young = age < r.min_age_ms;
        let why = if let Some(Tmp::Lean(pid)) = kind.filter(|_| age >= LEAN_TMP_STALE_MS) {
            (!may_be_server(pid)).then_some(Why::Tmp)
        } else if young {
            None
        } else if tmp && age >= r.tmp_stale_ms {
            Some(Why::Tmp)
        } else if used < r.expire_before_ms {
            Some(Why::Expired)
        } else if used <= r.plan.full_before_ms {
            Some(Why::Evicted)
        } else if used <= r.plan.part_before_ms && self.quota > 0 {
            self.quota = self.quota.saturating_sub(size);
            Some(Why::Evicted)
        } else {
            None
        };
        if let Some(why) = why {
            match fs::remove_file(entry.path()) {
                Ok(()) => {
                    match why {
                        Why::Tmp => self.acc.tmp_removed += 1,
                        Why::Expired => self.acc.expired += 1,
                        Why::Evicted => {
                            self.acc.evicted += 1;
                            self.acc.evicted_bytes += size;
                        }
                    }
                    return;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => self.acc.errors += 1,
            }
        }
        self.acc.files += 1;
        self.acc.bytes += size;
        if !young {
            self.acc.deletable[self.scale.bucket(age)] += size;
        }
    }
}

#[derive(Clone, Debug)]
pub struct JanitorConfig {
    /// The store never holds more than this.
    pub cap: u64,
    /// The store always leaves this much free on its volume.
    pub floor: u64,
    /// Entries unused for longer are deleted; 0: no limit.
    pub max_age_ms: u64,
    /// Files of the tree younger than this are never touched.
    pub min_age_ms: u64,
    /// Time between two routine walks of the tree.
    pub period_ms: u64,
}

/// Free bytes on the store's volume.
pub type FreeFn = Box<dyn Fn() -> Option<u64> + Send>;

/// Directory entries looked at in one step.
const STEP: usize = 512;
/// Free disk space is looked at this often between walks.
const CHECK_MS: u64 = 60_000;
/// A write to the result cache brings the next look forward, but not closer than this to the last.
const CHECK_AFTER_WRITE_MS: u64 = 1_000;
const MAX_PAUSE_MS: u64 = 250;

pub struct Janitor {
    cfg: JanitorConfig,
    free: FreeFn,
    walk: TreeWalk,
    scale: AgeScale,
    stats: Arc<StoreStats>,
    /// The last complete walk; `None` until the first one ends.
    last: Option<Totals>,
    walk_started: Option<Instant>,
    /// The walk under way carries out an eviction plan.
    evicting: bool,
    /// What the result cache gave up for the plan of the walk under way.
    freed_objects: u64,
    /// By how much the store was over its limit when the eviction under way was planned.
    over_before: u64,
    /// The last eviction did not bring the store closer to its limit: what is left is too young to
    /// delete, or deleting does not free disk space (snapshots). Cleared by the next routine walk, so
    /// that a hopeless eviction is tried once per period and not in a loop.
    stalled: bool,
    next_walk_ms: u64,
    next_step_ms: u64,
    next_check_ms: u64,
    last_check_ms: u64,
    /// Disk warning: the store is held at or below this size. `Some(u64::MAX)` until the size at the
    /// start of the warning is known.
    half: Option<u64>,
}

impl Janitor {
    /// `tree`: the directory of the engine's files. The first walk starts with the first `tick`.
    pub fn new(cfg: JanitorConfig, tree: PathBuf, free: FreeFn, stats: Arc<StoreStats>) -> Self {
        Janitor {
            cfg,
            free,
            walk: TreeWalk::new(tree),
            scale: AgeScale::default(),
            stats,
            last: None,
            walk_started: None,
            evicting: false,
            freed_objects: 0,
            over_before: 0,
            stalled: false,
            next_walk_ms: 0,
            next_step_ms: 0,
            next_check_ms: 0,
            last_check_ms: 0,
            half: None,
        }
    }

    /// Bytes of the tree as of the last complete walk.
    pub fn tree_bytes(&self) -> u64 {
        self.last.as_ref().map_or(0, |t| t.bytes)
    }

    pub fn walking(&self) -> bool {
        self.walk.active()
    }

    /// Does a bounded piece of work if one is due and returns in how many milliseconds it wants to be
    /// called again.
    pub fn tick(&mut self, store: &mut StoreWriter, now_ms: u64) -> u64 {
        if self.walk.active() {
            if now_ms >= self.next_step_ms {
                let t = Instant::now();
                if self.walk.step(STEP) {
                    self.end_walk(store, now_ms);
                } else {
                    // A routine walk leaves the disk alone three quarters of the time.
                    let spent = t.elapsed().as_millis() as u64;
                    let pause = if self.evicting { spent } else { 3 * spent };
                    self.next_step_ms = now_ms + pause.clamp(1, MAX_PAUSE_MS);
                }
            }
        } else if now_ms >= self.next_walk_ms {
            self.stalled = false;
            self.begin_walk(store, now_ms, Plan::default(), false);
        } else if now_ms >= self.next_check_ms {
            self.check(store, now_ms, false);
        }
        let due = if self.walk.active() { self.next_step_ms } else { self.next_walk_ms.min(self.next_check_ms) };
        due.saturating_sub(now_ms)
    }

    /// The result cache grew: look at the budget soon.
    pub fn wrote(&mut self) {
        self.next_check_ms = self.next_check_ms.min(self.last_check_ms + CHECK_AFTER_WRITE_MS);
    }

    /// A disk warning begins or ends. While it lasts nothing is written to the result cache and the
    /// store is brought down to half the size it had when the warning began.
    pub fn set_disk_warning(&mut self, store: &mut StoreWriter, on: bool, now_ms: u64) {
        store.set_paused(on);
        if !on {
            self.half = None;
            return;
        }
        if self.half.is_none() {
            self.half = Some(match &self.last {
                Some(last) => (store.bytes() + last.bytes) / 2,
                None => u64::MAX,
            });
            self.stalled = false;
            if !self.walk.active() && self.last.is_some() {
                self.check(store, now_ms, false);
            }
        }
    }

    fn begin_walk(&mut self, store: &mut StoreWriter, now_ms: u64, plan: Plan, evicting: bool) {
        let expire_before_ms = if self.cfg.max_age_ms > 0 { now_ms.saturating_sub(self.cfg.max_age_ms) } else { 0 };
        if expire_before_ms > 0 {
            store.expire(expire_before_ms);
        }
        let rules = Rules { expire_before_ms, min_age_ms: self.cfg.min_age_ms, tmp_stale_ms: 12 * self.cfg.min_age_ms, plan };
        self.evicting = evicting;
        self.walk_started = Some(Instant::now());
        self.next_step_ms = now_ms;
        if evicting {
            // The routine walk's clock is not reset: an eviction is extra work.
        } else {
            self.next_walk_ms = now_ms + self.cfg.period_ms;
        }
        if self.walk.start(rules, now_ms) {
            self.stats.walking.store(1, Relaxed);
        } else {
            self.end_walk(store, now_ms);
        }
    }

    fn end_walk(&mut self, store: &mut StoreWriter, now_ms: u64) {
        let t = self.walk.acc.clone();
        let s = &self.stats;
        s.tree_files.store(t.files, Relaxed);
        s.tree_bytes.store(t.bytes, Relaxed);
        s.tree_expired.fetch_add(t.expired, Relaxed);
        s.tree_evicted.fetch_add(t.evicted, Relaxed);
        s.tree_tmp_removed.fetch_add(t.tmp_removed, Relaxed);
        s.tree_errors.fetch_add(t.errors, Relaxed);
        s.walks.fetch_add(1, Relaxed);
        s.walking.store(0, Relaxed);
        s.last_walk_end_ms.store(now_ms, Relaxed);
        s.last_walk_took_ms.store(self.walk_started.take().map_or(0, |i| i.elapsed().as_millis() as u64), Relaxed);
        let evicted = self.evicting;
        self.evicting = false;
        self.freed_objects = 0;
        if self.half == Some(u64::MAX) {
            self.half = Some((store.bytes() + t.bytes) / 2);
        }
        self.last = Some(t);
        self.check(store, now_ms, evicted);
    }

    /// Compares the store with its limits and, when it is over, plans an eviction over both parts,
    /// oldest first, carries out the result cache's share and starts the walk that does the tree's.
    ///
    /// `after_eviction`: this is the look right after an eviction walk.
    fn check(&mut self, store: &mut StoreWriter, now_ms: u64, after_eviction: bool) {
        self.last_check_ms = now_ms;
        self.next_check_ms = now_ms + CHECK_MS.min(self.cfg.period_ms.max(1));
        let Some(last) = &self.last else { return };
        let total = store.bytes() + last.bytes;
        let budget = match (self.free)() {
            Some(free) => self.cfg.cap.min(total.saturating_add(free).saturating_sub(self.cfg.floor)),
            None => self.cfg.cap,
        };
        self.stats.budget_bytes.store(budget, Relaxed);
        // Over the budget: down to 90% of it, so that the next few writes do not start this again.
        let (limit, target) = match self.half {
            Some(half) if half < budget => (half, half),
            _ => (budget, budget / 10 * 9),
        };
        let over = total.saturating_sub(limit);
        if after_eviction && over >= self.over_before {
            self.stalled = true;
        }
        if over == 0 || self.stalled || self.walk.active() {
            return;
        }
        self.over_before = over;
        let mut ages = last.deletable;
        store.add_ages(&self.scale, last.ref_ms, &mut ages);
        if ages.iter().all(|b| *b == 0) {
            // Everything there is, is too young to delete.
            self.stalled = true;
            self.stats.over_budget.fetch_add(1, Relaxed);
            return;
        }
        let plan = self.scale.plan(&ages, last.ref_ms, total - target);
        let (freed, quota) = store.evict(&plan);
        self.freed_objects = freed;
        self.begin_walk(store, now_ms, Plan { quota, ..plan }, true);
        // Counted last: whoever sees the new count also sees the walk that belongs to it.
        self.stats.over_budget.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{lookup, CacheEntry, Lookup, StoreLayout};
    use crate::identity::{checksum, Key};
    use std::fs::File;
    use std::path::Path;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, UNIX_EPOCH};

    const BLOCK: u64 = 4096;
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    /// The tests' "now": file times are set relative to it.
    const NOW: u64 = 1_800_000_000_000;

    fn tmpdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lf-jan-{}-{}-{}", name, std::process::id(), platform::now_ms()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn key(n: u8) -> Key {
        Key(checksum(&[n]))
    }

    fn entry() -> CacheEntry {
        CacheEntry { exit_code: 0, stdout: std::sync::Arc::new(vec![b'x'; 10]), stats_json: String::new(), created_ms: 0 }
    }

    /// A file of the tree, last modified `age_ms` before `NOW`.
    fn file(root: &Path, name: &str, age_ms: u64) -> PathBuf {
        let p = root.join("commands").join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"{}").unwrap();
        age(&p, age_ms);
        p
    }

    /// Last modified and last read `age_ms` before `NOW`.
    fn age(p: &Path, age_ms: u64) {
        let t = UNIX_EPOCH + Duration::from_millis(NOW - age_ms);
        File::options().write(true).open(p).unwrap().set_times(fs::FileTimes::new().set_modified(t).set_accessed(t)).unwrap();
    }

    struct Fixture {
        root: PathBuf,
        layout: StoreLayout,
        store: StoreWriter,
        janitor: Janitor,
        stats: Arc<StoreStats>,
        /// What would be free on the volume if the store were empty.
        room: Arc<AtomicU64>,
        now: u64,
    }

    impl Fixture {
        fn new(name: &str, cfg: JanitorConfig) -> Self {
            let root = tmpdir(name);
            let layout = StoreLayout::new(&root);
            let stats = Arc::new(StoreStats::default());
            let store = StoreWriter::open(layout.clone(), false, stats.clone()).unwrap();
            let room = Arc::new(AtomicU64::new(u64::MAX / 4));
            let (r, st) = (room.clone(), stats.clone());
            // Deleting from the store frees disk space, as on a real volume.
            let free = move || Some(r.load(Relaxed).saturating_sub(st.bytes.load(Relaxed) + st.tree_bytes.load(Relaxed)));
            let janitor = Janitor::new(cfg, root.join("commands"), Box::new(free), stats.clone());
            Fixture { root, layout, store, janitor, stats, room, now: NOW }
        }

        /// Lets the janitor work until it has nothing due, with a clock that jumps to each deadline
        /// but not past `NOW + within_ms`.
        fn settle(&mut self, within_ms: u64) {
            let end = NOW + within_ms;
            for _ in 0..100_000 {
                let wait = self.janitor.tick(&mut self.store, self.now);
                if !self.janitor.walking() && self.now + wait > end {
                    return;
                }
                self.now += wait;
            }
            panic!("the janitor does not come to rest");
        }

        fn has(&self, name: &str) -> bool {
            self.root.join("commands").join(name).exists()
        }

        fn hit(&self, n: u8) -> bool {
            matches!(lookup(&self.layout, &key(n)), Lookup::Hit(_))
        }

        fn n(&self, f: impl Fn(&StoreStats) -> &AtomicU64) -> u64 {
            f(&self.stats).load(Relaxed)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn cfg() -> JanitorConfig {
        JanitorConfig { cap: u64::MAX / 4, floor: 0, max_age_ms: 7 * DAY, min_age_ms: 5 * MIN, period_ms: 10 * MIN }
    }

    #[test]
    fn age_classes() {
        let s = AgeScale::default();
        assert_eq!((s.bucket(0), s.bucket(59_999), s.bucket(60_000)), (0, 0, 1));
        for b in 1..BUCKETS {
            assert_eq!(s.bucket(s.floor_ms(b)), b);
            assert_eq!(s.bucket(s.floor_ms(b) - 1), b - 1);
        }
        assert_eq!(s.bucket(u64::MAX), BUCKETS - 1);
        assert!(s.floor_ms(BUCKETS - 1) > 120 * DAY);
        // A week is resolved to better than a day and a half.
        let week = s.bucket(7 * DAY);
        assert!(s.floor_ms(week + 1) - s.floor_ms(week) < 36 * HOUR);
    }

    #[test]
    fn plans_take_the_oldest_first() {
        let s = AgeScale::default();
        let mut bytes = [0u64; BUCKETS];
        bytes[10] = 100;
        bytes[20] = 50;
        bytes[30] = 30;
        let at = |b: usize| NOW - s.floor_ms(b);
        // Class 30 alone is enough.
        assert_eq!(s.plan(&bytes, NOW, 20), Plan { full_before_ms: at(31), part_before_ms: at(30), quota: 20 });
        // All of 30 and 20, and 5 bytes of 10.
        assert_eq!(s.plan(&bytes, NOW, 85), Plan { full_before_ms: at(11), part_before_ms: at(10), quota: 5 });
        // More than there is: everything.
        assert_eq!(s.plan(&bytes, NOW, 500), Plan { full_before_ms: NOW, part_before_ms: NOW, quota: 0 });
        // The oldest class has no upper bound.
        bytes[BUCKETS - 1] = 7;
        assert_eq!(s.plan(&bytes, NOW, 3), Plan { full_before_ms: 0, part_before_ms: at(BUCKETS - 1), quota: 3 });
    }

    #[test]
    fn unused_entries_expire_in_both_parts() {
        let mut f = Fixture::new("expire", cfg());
        f.store.put(&key(1), &entry(), NOW - 8 * DAY).unwrap();
        f.store.put(&key(2), &entry(), NOW - 8 * DAY).unwrap();
        f.store.put(&key(3), &entry(), NOW - 6 * DAY).unwrap();
        f.store.touch(&key(2), NOW - HOUR);
        file(&f.root, "ab/old", 8 * DAY);
        file(&f.root, "ab/old.facts", 9 * DAY);
        file(&f.root, "ab/recent", 6 * DAY);
        file(&f.root, "cd/fresh", 0);
        f.settle(0);
        assert_eq!((f.hit(1), f.hit(2), f.hit(3)), (false, true, true));
        assert_eq!((f.has("ab/old"), f.has("ab/old.facts"), f.has("ab/recent"), f.has("cd/fresh")), (false, false, true, true));
        assert_eq!((f.n(|s| &s.expired), f.n(|s| &s.tree_expired)), (1, 2));
        assert_eq!((f.n(|s| &s.tree_files), f.n(|s| &s.tree_bytes), f.n(|s| &s.walks)), (2, 2 * BLOCK, 1));
        assert_eq!(f.n(|s| &s.walking), 0);

        // The next routine walk comes one period later and finds what has aged meanwhile.
        f.settle(10 * MIN - 1);
        assert_eq!(f.n(|s| &s.walks), 1);
        age(&f.root.join("commands/ab/recent"), 8 * DAY);
        f.settle(10 * MIN);
        assert_eq!((f.n(|s| &s.walks), f.has("ab/recent"), f.n(|s| &s.tree_expired), f.n(|s| &s.tree_files)), (2, false, 3, 1));
    }

    #[test]
    fn no_age_limit_when_it_is_zero() {
        let mut f = Fixture::new("noage", JanitorConfig { max_age_ms: 0, ..cfg() });
        f.store.put(&key(1), &entry(), NOW - 400 * DAY).unwrap();
        file(&f.root, "ab/ancient", 400 * DAY);
        f.settle(0);
        assert!(f.hit(1) && f.has("ab/ancient"));
        assert_eq!((f.n(|s| &s.expired), f.n(|s| &s.tree_expired)), (0, 0));
    }

    #[test]
    fn a_read_of_an_engine_file_counts_as_a_use() {
        // Room for two blocks.
        let mut f = Fixture::new("read", JanitorConfig { cap: 2 * BLOCK, ..cfg() });
        for name in ["ab/read", "ab/read-before", "ab/unread", "ab/k.tmp5"] {
            file(&f.root, name, 8 * DAY);
        }
        file(&f.root, "ab/mid", 3 * DAY);
        let read = |name: &str, ago: u64| {
            let t = UNIX_EPOCH + Duration::from_millis(NOW - ago);
            File::open(f.root.join("commands").join(name)).unwrap().set_times(fs::FileTimes::new().set_accessed(t)).unwrap();
        };
        // Written eight days ago, read since by the engine.
        read("ab/read", DAY);
        read("ab/read-before", 4 * DAY);
        // A temporary file left behind is judged by its write alone.
        read("ab/k.tmp5", 0);
        f.settle(0);
        // Expired: the one not read in seven days. Then, three blocks where two fit: the least
        // recently used go first, by read and not by write: `read-before` (4 days), then `mid` (3).
        let left: Vec<&str> = ["ab/read", "ab/read-before", "ab/mid", "ab/unread", "ab/k.tmp5"].into_iter().filter(|n| f.has(n)).collect();
        assert_eq!(left, ["ab/read"]);
        assert_eq!((f.n(|s| &s.tree_expired), f.n(|s| &s.tree_evicted), f.n(|s| &s.tree_tmp_removed)), (1, 2, 1));
    }

    #[test]
    fn young_files_and_other_writers_temporaries_are_left_alone() {
        let mut f = Fixture::new("young", JanitorConfig { cap: 0, ..cfg() });
        // The budget is zero, so everything that may be deleted is deleted.
        file(&f.root, "ab/k1", 4 * MIN);
        file(&f.root, "ab/k1.tmp123456", 4 * MIN);
        file(&f.root, "ab/k2", 6 * MIN);
        file(&f.root, "ab/k3.tmp99", 30 * MIN);
        file(&f.root, "ab/k4.tmp77", 2 * HOUR);
        f.settle(0);
        assert_eq!((f.has("ab/k1"), f.has("ab/k1.tmp123456")), (true, true), "younger than five minutes");
        assert_eq!((f.has("ab/k2"), f.has("ab/k3.tmp99"), f.has("ab/k4.tmp77")), (false, false, false));
        // The temporary of an hour ago went as a leftover in the first walk, the others as evictions.
        assert_eq!((f.n(|s| &s.tree_tmp_removed), f.n(|s| &s.tree_evicted)), (1, 2));
        assert_eq!((f.n(|s| &s.tree_files), f.n(|s| &s.tree_bytes)), (2, 2 * BLOCK));
        // What is left is too young: the janitor does not walk in circles.
        let walks = f.n(|s| &s.walks);
        f.settle(MIN);
        assert_eq!(f.n(|s| &s.walks), walks);
    }

    #[test]
    fn temporary_names_of_the_engine_and_of_lean() {
        let k = |n: &str| tmp_kind(std::ffi::OsStr::new(n));
        for n in ["k.tmp5", "seg-3.lftm.tmp3", "x.olean.tmp123_456789_2", "img.tmp123.456789.2", "m.json.tmp77_8"] {
            assert_eq!(k(n), Some(Tmp::Engine), "{n}");
        }
        assert_eq!(k("x.olean.tmp.4242"), Some(Tmp::Lean(4242)));
        for n in ["k", "k.olean", "tmpfile", "x.tmp.", "x.tmp.12a", "x.tmpl.json"] {
            assert_eq!(k(n), None, "{n}");
        }
    }

    #[test]
    fn leans_temporaries_go_after_a_minute_unless_a_live_server_writes_them() {
        let mut f = Fixture::new("leantmp", cfg());
        let gone = {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let pid = c.id();
            c.wait().unwrap();
            pid
        };
        // a live process that is not a server: `sleep`, not this executable
        let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let me = std::process::id();
        file(&f.root, &format!("ab/a.olean.tmp.{gone}"), 2 * MIN);
        file(&f.root, &format!("ab/b.olean.tmp.{gone}"), MIN / 2);
        file(&f.root, &format!("ab/c.olean.tmp.{me}"), 2 * HOUR);
        file(&f.root, &format!("ab/d.olean.tmp.{}", other.id()), 2 * MIN);
        f.settle(0);
        let _ = other.kill();
        let _ = other.wait();
        let has = |n: &str, pid: u32| f.has(&format!("ab/{n}.olean.tmp.{pid}"));
        assert_eq!((has("a", gone), has("b", gone), has("c", me), has("d", other.id())), (false, true, true, false));
        assert_eq!(f.n(|s| &s.tree_tmp_removed), 2);
    }

    #[test]
    fn one_budget_for_both_parts_oldest_first() {
        // Room for ten blocks; the store holds sixteen: six in the result cache, ten in the tree.
        let mut f = Fixture::new("budget", JanitorConfig { cap: 10 * BLOCK, max_age_ms: 0, ..cfg() });
        for i in 0..6u8 {
            f.store.put(&key(i), &entry(), NOW - (i as u64 + 1) * DAY).unwrap();
        }
        for i in 0..10u64 {
            file(&f.root, &format!("{:02x}/f{i}", i), i * DAY + 12 * HOUR);
        }
        f.settle(0);
        // Down to nine blocks (90% of the budget): the seven oldest go, whichever part they are in.
        // By age in days: tree 9.5, 8.5, 7.5, 6.5, cache 6, tree 5.5, cache 5.
        let files: Vec<u64> = (0..10).filter(|i| f.has(&format!("{:02x}/f{i}", i))).collect();
        let cached: Vec<u8> = (0..6).filter(|i| f.hit(*i)).collect();
        assert_eq!(files, [0, 1, 2, 3, 4]);
        assert_eq!(cached, [0, 1, 2, 3]);
        assert_eq!((f.n(|s| &s.tree_evicted), f.n(|s| &s.evictions), f.n(|s| &s.over_budget)), (5, 2, 1));
        assert_eq!((f.n(|s| &s.tree_bytes), f.store.bytes(), f.n(|s| &s.budget_bytes)), (5 * BLOCK, 4 * BLOCK, 10 * BLOCK));
        assert_eq!(f.n(|s| &s.walks), 2, "one walk to count, one to evict");
    }

    #[test]
    fn files_of_one_age_are_evicted_by_quota_not_wholesale() {
        // Twenty files with the same time stamp, as after a copy of the store. Room for ten.
        let mut f = Fixture::new("quota", JanitorConfig { cap: 10 * BLOCK, max_age_ms: 0, ..cfg() });
        for i in 0..20 {
            file(&f.root, &format!("ab/f{i}"), 3 * DAY);
        }
        f.settle(0);
        assert_eq!((f.n(|s| &s.tree_files), f.n(|s| &s.tree_evicted)), (9, 11));
    }

    #[test]
    fn the_free_disk_floor_shrinks_the_budget() {
        let mut f = Fixture::new("floor", JanitorConfig { floor: 100 * BLOCK, max_age_ms: 0, ..cfg() });
        for i in 0..8 {
            file(&f.root, &format!("ab/f{i}"), (i + 1) * HOUR);
        }
        f.store.put(&key(1), &entry(), NOW - 30 * MIN).unwrap();
        f.store.put(&key(2), &entry(), NOW - 20 * HOUR).unwrap();
        // Plenty of room: nothing happens.
        f.settle(0);
        assert_eq!((f.n(|s| &s.tree_files), f.n(|s| &s.over_budget)), (8, 0));
        // 95 blocks free where 100 must stay free: the store of 10 blocks may keep 5, and is brought
        // to 90% of that, which is four whole blocks. The disk is looked at once a minute.
        f.room.store(105 * BLOCK, Relaxed);
        f.settle(MIN - 1);
        assert_eq!(f.n(|s| &s.over_budget), 0);
        f.settle(MIN);
        assert_eq!(f.n(|s| &s.budget_bytes), 5 * BLOCK);
        assert_eq!((f.hit(1), f.hit(2)), (true, false));
        let files: Vec<u64> = (0..8).filter(|i| f.has(&format!("ab/f{i}"))).collect();
        assert_eq!(files, [0, 1, 2]);
        assert_eq!(f.n(|s| &s.tree_bytes) + f.store.bytes(), 4 * BLOCK);
    }

    #[test]
    fn a_write_brings_the_budget_check_forward() {
        let mut f = Fixture::new("wrote", JanitorConfig { cap: 4 * BLOCK, max_age_ms: 0, ..cfg() });
        f.settle(0);
        for i in 0..6u8 {
            f.store.put(&key(i), &entry(), NOW - (10 - i as u64) * MIN).unwrap();
            f.janitor.wrote();
        }
        f.settle(999);
        assert_eq!(f.store.len(), 6);
        f.settle(1000);
        assert_eq!((f.store.len(), f.hit(0), f.hit(5)), (3, false, true));
    }

    #[test]
    fn a_disk_warning_stops_writes_and_halves_the_store() {
        let mut f = Fixture::new("disk", JanitorConfig { max_age_ms: 0, ..cfg() });
        for i in 0..6u8 {
            f.store.put(&key(i), &entry(), NOW - (i as u64 + 1) * HOUR).unwrap();
        }
        for i in 0..6 {
            file(&f.root, &format!("ab/f{i}"), (i + 1) * HOUR + 30 * MIN);
        }
        f.settle(0);
        assert_eq!(f.n(|s| &s.over_budget), 0);
        let now = f.now;
        f.janitor.set_disk_warning(&mut f.store, true, now);
        f.settle(0);
        // Twelve blocks become six: the six oldest of both parts go.
        assert_eq!(f.n(|s| &s.tree_bytes) + f.store.bytes(), 6 * BLOCK);
        let files: Vec<u64> = (0..6).filter(|i| f.has(&format!("ab/f{i}"))).collect();
        let cached: Vec<u8> = (0..6).filter(|i| f.hit(*i)).collect();
        assert_eq!((files, cached), (vec![0, 1, 2], vec![0, 1, 2]));
        // Nothing new is written while the warning lasts, and the half is not halved again.
        f.store.put(&key(9), &entry(), NOW).unwrap();
        assert!(!f.hit(9));
        assert_eq!((f.n(|s| &s.writes_skipped), f.n(|s| &s.writes_paused)), (1, 1));
        let now = f.now;
        f.janitor.set_disk_warning(&mut f.store, true, now);
        f.settle(20 * MIN);
        assert_eq!(f.n(|s| &s.tree_bytes) + f.store.bytes(), 6 * BLOCK);
        // The warning ends: writes resume.
        let now = f.now;
        f.janitor.set_disk_warning(&mut f.store, false, now);
        f.store.put(&key(9), &entry(), NOW).unwrap();
        assert!(f.hit(9));
        assert_eq!(f.n(|s| &s.writes_paused), 0);
    }

    #[test]
    fn a_missing_tree_is_an_empty_tree() {
        let mut f = Fixture::new("notree", JanitorConfig { cap: 2 * BLOCK, max_age_ms: 0, ..cfg() });
        for i in 0..4u8 {
            f.store.put(&key(i), &entry(), NOW - (i as u64 + 1) * HOUR).unwrap();
        }
        f.settle(0);
        assert_eq!((f.n(|s| &s.walks) >= 1, f.n(|s| &s.tree_files), f.store.len()), (true, 0, 1));
        assert!(f.hit(0));
    }

    #[test]
    fn deleting_that_frees_no_disk_space_is_not_repeated_in_a_loop() {
        // 95 blocks stay free whatever is deleted (a snapshot holds the blocks); 100 are wanted.
        let root = tmpdir("snapshot");
        let stats = Arc::new(StoreStats::default());
        let mut store = StoreWriter::open(StoreLayout::new(&root), false, stats.clone()).unwrap();
        for i in 0..40 {
            file(&root, &format!("ab/f{i}"), (i + 1) * HOUR);
        }
        let c = JanitorConfig { floor: 100 * BLOCK, max_age_ms: 0, ..cfg() };
        let mut j = Janitor::new(c, root.join("commands"), Box::new(|| Some(95 * BLOCK)), stats.clone());
        let mut now = NOW;
        let mut settle = |j: &mut Janitor, store: &mut StoreWriter, until: u64| loop {
            let wait = j.tick(store, now);
            if !j.walking() && now + wait > until {
                break;
            }
            now += wait;
        };
        settle(&mut j, &mut store, NOW);
        // One eviction for the five blocks missing (and a tenth more), then no further one although
        // the floor is still not met.
        assert_eq!(stats.over_budget.load(Relaxed), 1);
        let left = stats.tree_files.load(Relaxed);
        assert!((30..36).contains(&left), "{left} files left");
        settle(&mut j, &mut store, NOW + 9 * MIN);
        assert_eq!((stats.over_budget.load(Relaxed), stats.tree_files.load(Relaxed)), (1, left));
        // The next routine walk tries once more.
        settle(&mut j, &mut store, NOW + 10 * MIN);
        assert_eq!(stats.over_budget.load(Relaxed), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Cost of a walk over a large tree. Not run by default:
    /// `LF_JANITOR_FILES=1000000 cargo test --release -p lf-core -- --ignored --nocapture walk_of_a_large_tree`
    #[test]
    #[ignore]
    fn walk_of_a_large_tree() {
        let n: u64 = std::env::var("LF_JANITOR_FILES").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
        let mut f = Fixture::new("big", cfg());
        let t = Instant::now();
        let old = UNIX_EPOCH + Duration::from_millis(NOW - 8 * DAY);
        let recent = UNIX_EPOCH + Duration::from_millis(NOW - DAY);
        for d in 0..256 {
            fs::create_dir_all(f.root.join(format!("commands/{d:02x}"))).unwrap();
        }
        for i in 0..n {
            let p = f.root.join(format!("commands/{:02x}/{:032x}", i % 256, i));
            let file = File::create(&p).unwrap();
            let t = if i % 4 == 0 { old } else { recent };
            file.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t)).unwrap();
        }
        println!("{n} files created in {:.1} s", t.elapsed().as_secs_f64());
        for round in ["expiring a quarter", "counting only"] {
            let (mut steps, mut work, mut paused) = (0u64, Duration::ZERO, 0u64);
            f.now += 10 * MIN;
            loop {
                let t = Instant::now();
                let wait = f.janitor.tick(&mut f.store, f.now);
                work += t.elapsed();
                steps += 1;
                if !f.janitor.walking() {
                    break;
                }
                paused += wait;
                f.now += wait;
            }
            println!(
                "{round}: {} files left, {} expired in all; {steps} steps, {:.2} s of work ({:.1} us per file), {:.1} s of pauses",
                f.n(|s| &s.tree_files),
                f.n(|s| &s.tree_expired),
                work.as_secs_f64(),
                work.as_secs_f64() * 1e6 / n as f64,
                paused as f64 / 1000.0
            );
        }
        assert_eq!(f.n(|s| &s.tree_files), n - n.div_ceil(4));
    }

    #[test]
    fn a_large_tree_is_walked_in_steps() {
        let mut f = Fixture::new("steps", cfg());
        for i in 0..1500 {
            file(&f.root, &format!("{:02x}/f{i}", i % 7), if i % 3 == 0 { 8 * DAY } else { DAY });
        }
        let mut pauses = 0;
        loop {
            let wait = f.janitor.tick(&mut f.store, f.now);
            if !f.janitor.walking() {
                break;
            }
            assert!(wait <= MAX_PAUSE_MS, "pause of {wait} ms between steps");
            pauses += (wait > 0) as u32;
            f.now += wait;
        }
        assert!(pauses >= 2, "1500 files and 8 directories in steps of {STEP}: {pauses} pauses");
        assert_eq!((f.n(|s| &s.tree_expired), f.n(|s| &s.tree_files)), (500, 1000));
    }
}
