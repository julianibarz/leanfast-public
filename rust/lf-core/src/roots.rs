//! Dependencies by content: one fingerprint for everything a check can import through `LEAN_PATH`.
//!
//! Lean resolves module `A.B` in the first root that has a directory `A` or a file `A.olean`, and reads
//! `A/B.olean` there with its companions (`.olean.server`, `.olean.private`, `.ir`). So a root is
//! described by the names of its top-level directories and by the path and content of every such file
//! under it, the root's own path left out: two overlay directories with the same files are the same
//! dependency. A static root (its files only change together with the configured generation id) is
//! described by its position and path, and by the generation of its files: the path and key
//! (device, inode, size, modification and change times) of every file an import can read in it,
//! without reading them. That generation is taken again after `STATIC_RECHECK`, so a module rebuilt
//! under a static root, at the same size or with its times kept, is a new dependency at most that long
//! after. (The toolchain's own library is named by the toolchain's identity and is not walked.)
//!
//! Content hashes are remembered by (device, inode, size, modification time, change time), so a
//! repeat costs one directory listing and one `stat` per file. A file changed less than `SETTLE` ago is
//! read every time: a second change inside one tick of the file system's clock would leave the same
//! times. The table takes no lock and nobody waits at it: a slot carries a sequence number, a writer
//! claims the slot with one compare-and-swap or leaves it alone, and a reader that finds a write under
//! way counts the slot as empty. A slot whose writer died stays empty for ever. The table can be
//! saved to a file and loaded from it: an entry stands for a file only while a `stat` of the file
//! gives its key, so a loaded entry is checked like any other.
//!
//! Listing, `stat` and hashing are spread over helper threads when there is enough of them to do:
//! a pool of `HELPERS_MAX` threads for the whole process (not part of `thread_budget`), started when
//! first needed, with the niceness of the thread that started them. A fingerprint takes the helpers
//! that are idle, without waiting, and works through its list itself as well. Nobody waits for a
//! helper: what a helper has taken and not finished when the asking thread runs out of work, the
//! asking thread does again itself, and the helper's late result is dropped.

use crate::sync::{Inbox, Stack};
use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::ops::Deref;
use std::os::unix::fs::MetadataExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Entries of the table of remembered hashes (72 bytes each: 38 MB). Production rc9n, l2s-lean-3: one
/// walked root held 61,144 importable files (19.4 GB) and the table had 32,768 slots, so every request
/// hashed some 25,000 of them again (9.9 GB, median 0.5 s, p90 3.6 s).
const SLOTS: usize = 1 << 19;
const PROBES: usize = 4;
const SETTLE: Duration = Duration::from_secs(2);
/// Deeper trees than this are not fingerprinted. (A cycle of symbolic links ends earlier: the system
/// stops following it.)
const MAX_DEPTH: usize = 64;
/// Helper threads of all fingerprints together.
const HELPERS_MAX: usize = 7;
/// Work worth one more thread: directories to list, files to `stat`, bytes to hash.
const DIRS_PER_HELPER: usize = 16;
const BYTES_PER_HELPER: u64 = 4 << 20;
const READ_BUFFER: usize = 256 << 10;
const FILE_MAGIC: &[u8; 8] = b"LFDEPS01";
/// How long a static root's generation stands for it.
const STATIC_RECHECK: Duration = Duration::from_secs(1);
/// Marks a static root's generation in the table (third word of its key).
const STATIC_MAGIC: u64 = 0x5354_4154_4943_4745;

/// What fingerprints cost: files read and hashed, files whose hash was remembered, bytes read, and
/// the time spent listing directories and taking `stat`s (`walk_ns`) and reading and hashing
/// (`hash_ns`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub hashed: u64,
    pub remembered: u64,
    pub bytes: u64,
    pub walk_ns: u64,
    pub hash_ns: u64,
}

impl Cost {
    /// What was added since `before`.
    pub fn since(self, before: Cost) -> Cost {
        Cost {
            hashed: self.hashed - before.hashed,
            remembered: self.remembered - before.remembered,
            bytes: self.bytes - before.bytes,
            walk_ns: self.walk_ns - before.walk_ns,
            hash_ns: self.hash_ns - before.hash_ns,
        }
    }

    fn add(&mut self, o: Cost) {
        self.hashed += o.hashed;
        self.remembered += o.remembered;
        self.bytes += o.bytes;
        self.walk_ns += o.walk_ns;
        self.hash_ns += o.hash_ns;
    }
}

thread_local! {
    static ON_THIS_THREAD: Cell<Cost> = const { Cell::new(Cost { hashed: 0, remembered: 0, bytes: 0, walk_ns: 0, hash_ns: 0 }) };
}

/// The cost of the fingerprints this thread has asked for so far, their helpers' work included: the
/// difference across one call is that call's.
pub fn cost_on_this_thread() -> Cost {
    ON_THIS_THREAD.with(Cell::get)
}

/// Jobs that a helper took, so far.
static LENT: AtomicU64 = AtomicU64::new(0);

/// A list of work that helpers and the asking thread take items of.
trait Help: Send + Sync {
    fn help(&self);
}

struct Job<T, R, F> {
    items: Vec<T>,
    next: AtomicUsize,
    /// Results that helpers finished: pushed before `done[i]` is set.
    finished: Stack<(usize, R)>,
    done: Vec<AtomicBool>,
    f: F,
}

impl<T: Send + Sync, R: Send, F: Fn(&T) -> R + Send + Sync> Help for Job<T, R, F> {
    fn help(&self) {
        loop {
            let i = self.next.fetch_add(1, SeqCst);
            let Some(item) = self.items.get(i) else { return };
            self.finished.push((i, (self.f)(item)));
            self.done[i].store(true, SeqCst);
        }
    }
}

struct Helper {
    /// Taken for a job; given back by the helper when it has run out of items.
    busy: AtomicBool,
    started: AtomicBool,
    inbox: Inbox<Arc<dyn Help>>,
}

static POOL: [Helper; HELPERS_MAX] =
    [const { Helper { busy: AtomicBool::new(false), started: AtomicBool::new(false), inbox: Inbox::new() } }; HELPERS_MAX];

fn helper_main(h: &'static Helper) {
    let mut jobs = VecDeque::new();
    loop {
        h.inbox.drain(&mut jobs);
        if jobs.is_empty() {
            h.inbox.park(None);
            continue;
        }
        while let Some(job) = jobs.pop_front() {
            // A panic loses this helper's item, which the asking thread does again; the helper stays.
            let _ = catch_unwind(AssertUnwindSafe(|| job.help()));
        }
        h.busy.store(false, SeqCst);
    }
}

/// Gives `job` to up to `want` idle helpers; how many took it.
fn lend(job: &Arc<dyn Help>, want: usize) -> usize {
    let mut lent = 0;
    for h in POOL.iter() {
        if lent == want {
            break;
        }
        if h.busy.compare_exchange(false, true, SeqCst, SeqCst).is_err() {
            continue;
        }
        if !h.started.swap(true, SeqCst) {
            let spawned = std::thread::Builder::new().name("lf-deps".into()).stack_size(256 << 10).spawn(move || helper_main(h));
            if spawned.is_err() {
                h.started.store(false, SeqCst);
                h.busy.store(false, SeqCst);
                continue;
            }
        }
        h.inbox.push(job.clone());
        LENT.fetch_add(1, Relaxed);
        lent += 1;
    }
    lent
}

/// `f` of every item, in order, on this thread and up to `want` idle helpers.
fn spread<T, R, F>(items: Vec<T>, want: usize, f: F) -> Vec<R>
where
    T: Send + Sync + 'static,
    R: Send + 'static,
    F: Fn(&T) -> R + Send + Sync + 'static,
{
    let want = want.min(items.len().saturating_sub(1));
    if want == 0 {
        return items.iter().map(f).collect();
    }
    let n = items.len();
    let job = Arc::new(Job { done: (0..n).map(|_| AtomicBool::new(false)).collect(), items, next: AtomicUsize::new(0), finished: Stack::new(), f });
    let shared: Arc<dyn Help> = job.clone();
    if lend(&shared, want) == 0 {
        return job.items.iter().map(&job.f).collect();
    }
    let mut out: Vec<Option<R>> = (0..n).map(|_| None).collect();
    loop {
        let i = job.next.fetch_add(1, SeqCst);
        let Some(item) = job.items.get(i) else { break };
        out[i] = Some((job.f)(item));
    }
    // What a helper has taken and not finished is done here again: nobody waits for a helper.
    let finished: Vec<bool> = job.done.iter().map(|d| d.load(SeqCst)).collect();
    for i in 0..n {
        if out[i].is_none() && !finished[i] {
            out[i] = Some((job.f)(&job.items[i]));
        }
    }
    let mut late = VecDeque::new();
    job.finished.take_all(&mut late);
    for (i, r) in late {
        if out[i].is_none() {
            out[i] = Some(r);
        }
    }
    out.into_iter().map(|r| r.expect("every item is done here or was finished by a helper")).collect()
}

type FileKey = [u64; 5];

/// The finalizer of splitmix64: neighbouring inodes and times land far apart.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
type Hash = [u8; 32];

const WORDS: usize = 9;

fn key_of(meta: &fs::Metadata) -> FileKey {
    [
        meta.dev(),
        meta.ino(),
        meta.size(),
        (meta.mtime() as u64) << 30 ^ meta.mtime_nsec() as u64,
        (meta.ctime() as u64) << 30 ^ meta.ctime_nsec() as u64,
    ]
}

/// One remembered file: five words of key, four of hash. `seq` is 0 before the first write and odd
/// during one.
struct Slot {
    seq: AtomicU64,
    words: [AtomicU64; WORDS],
}

impl Slot {
    fn read(&self) -> Option<[u64; WORDS]> {
        let seq = self.seq.load(SeqCst);
        if seq == 0 || seq & 1 == 1 {
            return None;
        }
        let words = std::array::from_fn(|i| self.words[i].load(SeqCst));
        (self.seq.load(SeqCst) == seq).then_some(words)
    }

    fn write(&self, words: &[u64; WORDS]) -> bool {
        let seq = self.seq.load(SeqCst);
        if seq & 1 == 1 || self.seq.compare_exchange(seq, seq + 1, SeqCst, SeqCst).is_err() {
            return false;
        }
        for (slot, word) in self.words.iter().zip(words) {
            slot.store(*word, SeqCst);
        }
        self.seq.store(seq + 2, SeqCst);
        true
    }
}

pub struct RootFingerprints {
    table: Arc<Table>,
    /// Helpers one fingerprint may ask for.
    helpers: usize,
}

impl Deref for RootFingerprints {
    type Target = Table;
    fn deref(&self) -> &Table {
        &self.table
    }
}

/// The remembered content hashes, and the counters.
pub struct Table {
    slots: Box<[Slot]>,
    settle: Duration,
    /// Which of a key's slots the next write replaces when all of them are taken.
    turn: AtomicU64,
    /// The table holds entries that `save` has not written.
    dirty: AtomicBool,
    /// Fingerprints computed, files read and hashed, files whose hash was remembered, bytes read,
    /// requests whose search path could not be fingerprinted, and entries loaded from a file.
    pub computed: AtomicU64,
    pub files_hashed: AtomicU64,
    pub files_remembered: AtomicU64,
    pub bytes_hashed: AtomicU64,
    pub unknown: AtomicU64,
    pub loaded: AtomicU64,
    /// Remembered hashes pushed out of the table by others (a table too small for the roots).
    pub evicted: AtomicU64,
}

impl Default for RootFingerprints {
    fn default() -> Self {
        Self::sized(SLOTS, SETTLE, HELPERS_MAX)
    }
}

/// Whether an import can read a file of this name.
fn importable(name: &str) -> bool {
    name.contains(".olean") || name.ends_with(".ir")
}

/// A search path entry as an absolute path without trailing slashes, the way the static-root patterns
/// are matched.
pub fn absolute_root(cwd: &str, entry: &str) -> String {
    let abs = if entry.starts_with('/') { entry.to_string() } else { format!("{}/{entry}", cwd.trim_end_matches('/')) };
    if abs.len() > 1 {
        abs.trim_end_matches('/').to_string()
    } else {
        abs
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A directory to list, and its path relative to the root with a trailing slash.
struct Dir {
    path: PathBuf,
    rel: String,
}

/// A file an import can read, as its `stat` found it, and its hash if remembered; its path only if
/// not.
struct Found {
    path: PathBuf,
    rel: String,
    key: FileKey,
    hash: Option<Hash>,
}

enum Seen {
    Dir(Dir),
    File(Found),
}

impl RootFingerprints {
    pub fn new() -> Self {
        Self::default()
    }

    fn sized(slots: usize, settle: Duration, helpers: usize) -> Self {
        let table = Table {
            slots: (0..slots).map(|_| Slot { seq: AtomicU64::new(0), words: std::array::from_fn(|_| AtomicU64::new(0)) }).collect(),
            settle,
            turn: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            computed: AtomicU64::new(0),
            files_hashed: AtomicU64::new(0),
            files_remembered: AtomicU64::new(0),
            bytes_hashed: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
            loaded: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
        };
        RootFingerprints { table: Arc::new(table), helpers }
    }

    /// The fingerprint of `lean_path` as seen from `cwd`, or `None` when it cannot be established: an
    /// empty entry (Lean reads it as a root of its own), or a root that cannot be read.
    pub fn fingerprint(&self, cwd: &str, lean_path: &str, is_static: &dyn Fn(&str) -> bool) -> Option<String> {
        self.fingerprint_pinned(cwd, lean_path, is_static, &|_| false)
    }

    /// `fingerprint`, with the static roots that `pinned` names (the toolchain's library) counted by
    /// their path only.
    pub fn fingerprint_pinned(&self, cwd: &str, lean_path: &str, is_static: &dyn Fn(&str) -> bool, pinned: &dyn Fn(&str) -> bool) -> Option<String> {
        let mut cost = Cost::default();
        let found = self.compute(cwd, lean_path, is_static, pinned, &mut cost);
        // From the asking thread's count: work that a helper and this thread both did counts once.
        self.files_hashed.fetch_add(cost.hashed, Relaxed);
        self.files_remembered.fetch_add(cost.remembered, Relaxed);
        self.bytes_hashed.fetch_add(cost.bytes, Relaxed);
        ON_THIS_THREAD.with(|c| {
            let mut sum = c.get();
            sum.add(cost);
            c.set(sum);
        });
        (if found.is_some() { &self.computed } else { &self.unknown }).fetch_add(1, Relaxed);
        found
    }

    fn compute(&self, cwd: &str, lean_path: &str, is_static: &dyn Fn(&str) -> bool, pinned: &dyn Fn(&str) -> bool, cost: &mut Cost) -> Option<String> {
        let mut h = blake3::Hasher::new_derive_key("leanfast 2026-11 search path fingerprint v2");
        if !lean_path.is_empty() {
            for entry in lean_path.split(':') {
                if entry.is_empty() {
                    return None;
                }
                let abs = absolute_root(cwd, entry);
                if is_static(&abs) {
                    h.update(b"S");
                    h.update(&(abs.len() as u64).to_le_bytes());
                    h.update(abs.as_bytes());
                    if !pinned(&abs) {
                        h.update(&self.static_generation(Path::new(&abs))?);
                    }
                } else {
                    h.update(b"C");
                    h.update(&self.root(Path::new(&abs), cost)?);
                }
            }
        }
        Some(hex(h.finalize().as_bytes()))
    }

    /// The generation of a static root: every importable file's path and key, none of them read. Kept in
    /// the table under a key no file has (this process's nonce, the root, the current `STATIC_RECHECK`
    /// interval), so that it is taken at most once per interval and root without a lock.
    fn static_generation(&self, root: &Path) -> Option<Hash> {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        let mut nonce = NONCE.load(SeqCst);
        if nonce == 0 {
            let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
            let mine = mix(t ^ (std::process::id() as u64) << 32) | 1 << 63;
            nonce = match NONCE.compare_exchange(0, mine, SeqCst, SeqCst) {
                Ok(_) => mine,
                Err(other) => other,
            };
        }
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let interval = (since.as_nanos() / STATIC_RECHECK.as_nanos().max(1)) as u64;
        let path = root.as_os_str().as_encoded_bytes();
        let id = u64::from_le_bytes(blake3::hash(path).as_bytes()[..8].try_into().unwrap());
        let key: FileKey = [nonce, id, STATIC_MAGIC, interval, 0];
        if let Some(g) = self.recall(&key) {
            return Some(g);
        }
        let mut tops: Vec<String> = Vec::new();
        let mut files: Vec<Found> = Vec::new();
        match fs::metadata(root) {
            Ok(m) if m.is_dir() => self.walk(root, &mut tops, &mut files)?,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let mut rows: Vec<(&str, Option<&FileKey>)> = tops.iter().map(|t| (t.as_str(), None)).collect();
        rows.extend(files.iter().map(|f| (f.rel.as_str(), Some(&f.key))));
        rows.sort();
        let mut h = blake3::Hasher::new_derive_key("leanfast 2026-11 static root generation v1");
        for (name, k) in &rows {
            h.update(&(name.len() as u64).to_le_bytes());
            h.update(name.as_bytes());
            match k {
                Some(k) => k.iter().for_each(|w| {
                    h.update(&w.to_le_bytes());
                }),
                None => {
                    h.update(b"/");
                }
            }
        }
        let g = *h.finalize().as_bytes();
        let mut words = [0u64; WORDS];
        words[..5].copy_from_slice(&key);
        for (i, c) in g.chunks_exact(8).enumerate() {
            words[5 + i] = u64::from_le_bytes(c.try_into().unwrap());
        }
        self.remember(&words);
        Some(g)
    }

    /// What one root holds for an import. A root that does not exist holds nothing.
    fn root(&self, root: &Path, cost: &mut Cost) -> Option<Hash> {
        let t = Instant::now();
        let mut tops: Vec<String> = Vec::new();
        let mut files: Vec<Found> = Vec::new();
        match fs::metadata(root) {
            Ok(m) if m.is_dir() => self.walk(root, &mut tops, &mut files)?,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        cost.walk_ns += t.elapsed().as_nanos() as u64;

        let t = Instant::now();
        let mut unknown: Vec<usize> = (0..files.len()).filter(|&i| files[i].hash.is_none()).collect();
        cost.remembered += (files.len() - unknown.len()) as u64;
        if !unknown.is_empty() {
            // Largest first, so that no helper is left with a large file at the end.
            unknown.sort_by_key(|&i| std::cmp::Reverse(files[i].key[2]));
            let bytes: u64 = unknown.iter().map(|&i| files[i].key[2]).sum();
            let want = ((bytes / BYTES_PER_HELPER) as usize).min(self.helpers);
            let todo: Vec<(PathBuf, FileKey)> = unknown.iter().map(|&i| (std::mem::take(&mut files[i].path), files[i].key)).collect();
            let table = self.table.clone();
            let read = spread(todo, want, move |(path, key)| table.hash_file(path, key));
            for (i, r) in unknown.into_iter().zip(read) {
                let (hash, n) = r?;
                files[i].hash = Some(hash);
                cost.hashed += 1;
                cost.bytes += n;
            }
            cost.hash_ns += t.elapsed().as_nanos() as u64;
        }

        let mut rows: Vec<(&str, Option<&Hash>)> = tops.iter().map(|t| (t.as_str(), None)).collect();
        rows.extend(files.iter().map(|f| (f.rel.as_str(), f.hash.as_ref())));
        rows.sort();
        let mut h = blake3::Hasher::new();
        for (name, content) in &rows {
            h.update(&(name.len() as u64).to_le_bytes());
            h.update(name.as_bytes());
            match content {
                Some(c) => h.update(*c),
                None => h.update(b"/"),
            };
        }
        Some(*h.finalize().as_bytes())
    }

    /// Lists `root` level by level: the names of its top-level directories, and every file under it
    /// that an import can read, with its key and, if remembered, its hash.
    fn walk(&self, root: &Path, tops: &mut Vec<String>, files: &mut Vec<Found>) -> Option<()> {
        let mut level = vec![Dir { path: root.to_path_buf(), rel: String::new() }];
        for depth in 0.. {
            if level.is_empty() {
                return Some(());
            }
            if depth > MAX_DEPTH {
                return None;
            }
            let want = (level.len() / DIRS_PER_HELPER).min(self.helpers);
            let table = self.table.clone();
            let seen = spread(std::mem::take(&mut level), want, move |d| table.list(d)).into_iter().collect::<Option<Vec<_>>>()?;
            for seen in seen.into_iter().flatten() {
                match seen {
                    Seen::Dir(d) => {
                        if depth == 0 {
                            tops.push(d.rel.trim_end_matches('/').to_string());
                        }
                        level.push(d);
                    }
                    Seen::File(f) => files.push(f),
                }
            }
        }
        unreachable!()
    }

}

impl Table {
    /// What directory `d` holds for an import, or `None` if it cannot be listed.
    fn list(&self, d: &Dir) -> Option<Vec<Seen>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&d.path).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let kind = entry.file_type().ok()?;
            let rel = format!("{}{name}", d.rel);
            if kind.is_dir() {
                out.push(Seen::Dir(Dir { path: entry.path(), rel: rel + "/" }));
                continue;
            }
            if kind.is_file() && !importable(&name) {
                continue;
            }
            // A plain file is looked up relative to the open directory, which costs less than by
            // path. Anything else is followed, as Lean reads; a link that leads nowhere holds nothing.
            let meta = if kind.is_file() { entry.metadata() } else { fs::metadata(entry.path()) };
            let Ok(meta) = meta else { continue };
            if meta.is_dir() {
                out.push(Seen::Dir(Dir { path: entry.path(), rel: rel + "/" }));
            } else if meta.is_file() && importable(&name) {
                let key = key_of(&meta);
                let hash = self.recall(&key);
                let path = if hash.is_none() { entry.path() } else { PathBuf::new() };
                out.push(Seen::File(Found { path, rel, key, hash }));
            }
        }
        Some(out)
    }

    fn slot_of(&self, key: &FileKey, i: usize) -> &Slot {
        let start = key.iter().fold(0u64, |a, w| mix(a ^ w)) as usize;
        &self.slots[(start + i) % self.slots.len()]
    }

    fn recall(&self, key: &FileKey) -> Option<Hash> {
        for i in 0..PROBES {
            if let Some(words) = self.slot_of(key, i).read().filter(|w| w[..5] == *key) {
                let mut hash = [0u8; 32];
                for (bytes, word) in hash.chunks_exact_mut(8).zip(&words[5..]) {
                    bytes.copy_from_slice(&word.to_le_bytes());
                }
                return Some(hash);
            }
        }
        None
    }

    /// Whether the entry was added.
    fn remember(&self, words: &[u64; WORDS]) -> bool {
        let key: FileKey = words[..5].try_into().unwrap();
        let mut free = Vec::with_capacity(PROBES);
        for i in 0..PROBES {
            match self.slot_of(&key, i).read() {
                Some(w) if w[..5] == key => return false,
                Some(_) => {}
                None => free.push(i),
            }
        }
        if free.is_empty() {
            self.evicted.fetch_add(1, Relaxed);
            free.push(self.turn.fetch_add(1, Relaxed) as usize % PROBES);
        }
        // A slot another writer has just claimed is left to it.
        free.into_iter().any(|i| self.slot_of(&key, i).write(words))
    }

    /// The hash of the file that a `stat` found with `key`, and the bytes read. Remembered only if
    /// the open file still has that key after the read, and changed more than `settle` ago.
    fn hash_file(&self, path: &Path, key: &FileKey) -> Option<(Hash, u64)> {
        let mut file = fs::File::open(path).ok()?;
        let before = file.metadata().ok().map(|m| key_of(&m));
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; READ_BUFFER];
        let mut n = 0u64;
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => {
                    h.update(&buf[..k]);
                    n += k as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        let hash = *h.finalize().as_bytes();
        let after = file.metadata().ok().map(|m| key_of(&m));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(i64::MAX);
        let changed = (key[3] >> 30).max(key[4] >> 30) as i64;
        let settled = now.saturating_sub(changed) > self.settle.as_secs() as i64;
        if (settled || self.settle.is_zero()) && before.as_ref() == Some(key) && after.as_ref() == Some(key) && n == key[2] {
            let mut words = [0u64; WORDS];
            words[..5].copy_from_slice(key);
            for (word, bytes) in words[5..].iter_mut().zip(hash.chunks_exact(8)) {
                *word = u64::from_le_bytes(bytes.try_into().unwrap());
            }
            if self.remember(&words) {
                self.dirty.store(true, SeqCst);
            }
        }
        Some((hash, n))
    }

    /// Writes the table to `file` (by way of a file in `tmp_dir`) if it holds entries not yet
    /// written. Whether it wrote.
    pub fn save(&self, file: &Path, tmp_dir: &Path) -> std::io::Result<bool> {
        if !self.dirty.swap(false, SeqCst) {
            return Ok(false);
        }
        let mut body = Vec::with_capacity(16 + self.slots.len() / 4 * WORDS * 8);
        body.extend_from_slice(FILE_MAGIC);
        body.extend_from_slice(&0u64.to_le_bytes());
        let mut n = 0u64;
        // a static root's generation stands for one interval of this process only
        for words in self.slots.iter().filter_map(Slot::read).filter(|w| w[2] != STATIC_MAGIC) {
            words.iter().for_each(|w| body.extend_from_slice(&w.to_le_bytes()));
            n += 1;
        }
        body[8..16].copy_from_slice(&n.to_le_bytes());
        let sum = *blake3::hash(&body).as_bytes();
        body.extend_from_slice(&sum);
        let tmp = tmp_dir.join(format!("deps-hashes-{}", std::process::id()));
        let written = fs::create_dir_all(tmp_dir).and_then(|_| fs::write(&tmp, &body)).and_then(|_| fs::rename(&tmp, file));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            self.dirty.store(true, SeqCst);
            return Err(e);
        }
        Ok(true)
    }

    /// Adds the entries that `save` wrote to `file`. A file that is not there holds none; one that is
    /// damaged is an error and adds none.
    pub fn load(&self, file: &Path) -> Result<u64, String> {
        let body = match fs::read(file) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let damaged = || format!("{} is damaged", file.display());
        if body.len() < 48 || &body[..8] != FILE_MAGIC {
            return Err(damaged());
        }
        let (data, sum) = body.split_at(body.len() - 32);
        let n = u64::from_le_bytes(data[8..16].try_into().unwrap());
        if *blake3::hash(data).as_bytes() != sum || (data.len() - 16) as u64 != n.saturating_mul(WORDS as u64 * 8) {
            return Err(damaged());
        }
        let mut added = 0;
        for entry in data[16..].chunks_exact(WORDS * 8) {
            let words: [u64; WORDS] = std::array::from_fn(|i| u64::from_le_bytes(entry[i * 8..i * 8 + 8].try_into().unwrap()));
            added += self.remember(&words) as u64;
        }
        self.loaded.fetch_add(added, Relaxed);
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lf-roots-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn put(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn fp(r: &RootFingerprints, cwd: &Path, lean_path: &str) -> Option<String> {
        r.fingerprint(cwd.to_str().unwrap(), lean_path, &|abs| abs.ends_with("/static"))
    }

    #[test]
    fn roots_are_told_apart_by_what_an_import_can_read() {
        let d = scratch("content");
        let r = RootFingerprints::new();
        for name in ["one", "two"] {
            put(&d.join(name), "A/B.olean", "b");
            put(&d.join(name), "A.olean", "a");
            put(&d.join(name), "A/B.ilean", name);
            put(&d.join(name), "notes.txt", name);
        }
        let one = fp(&r, &d, "one").unwrap();
        // The same files under another path, given relative or absolute, with or without a slash.
        assert_eq!(fp(&r, &d, "two").unwrap(), one);
        assert_eq!(fp(&r, &d.join("one"), d.join("two").to_str().unwrap()).unwrap(), one);
        assert_eq!(fp(&r, &d, "two/").unwrap(), one);
        // Files an import does not read change nothing; the others do, by content and by name.
        put(&d.join("two"), "A/B.trace", "x");
        assert_eq!(fp(&r, &d, "two").unwrap(), one);
        put(&d.join("two"), "A/B.olean", "B");
        let changed = fp(&r, &d, "two").unwrap();
        assert_ne!(changed, one);
        put(&d.join("two"), "A/B.olean", "b");
        assert_eq!(fp(&r, &d, "two").unwrap(), one);
        for (rel, content) in [("A/C.olean", "c"), ("A/B.olean.private", "p"), ("A/B.ir", "i")] {
            put(&d.join("two"), rel, content);
            assert_ne!(fp(&r, &d, "two").unwrap(), one, "{rel}");
            fs::remove_file(d.join("two").join(rel)).unwrap();
            assert_eq!(fp(&r, &d, "two").unwrap(), one, "{rel}");
        }
        // An empty top-level directory hides the package of that name in later roots.
        fs::create_dir(d.join("two/Mathlib")).unwrap();
        assert_ne!(fp(&r, &d, "two").unwrap(), one);
        fs::remove_dir(d.join("two/Mathlib")).unwrap();
        // Deeper empty directories hide nothing.
        fs::create_dir(d.join("two/A/Empty")).unwrap();
        assert_eq!(fp(&r, &d, "two").unwrap(), one);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn order_static_roots_and_roots_that_are_not_there() {
        let d = scratch("order");
        let r = RootFingerprints::new();
        put(&d.join("a"), "A.olean", "a");
        put(&d.join("b"), "B.olean", "b");
        put(&d.join("static"), "S.olean", "s");
        let ab = fp(&r, &d, "a:b").unwrap();
        assert_ne!(fp(&r, &d, "b:a").unwrap(), ab);
        assert_ne!(fp(&r, &d, "a").unwrap(), ab);
        // A root that does not exist holds nothing, like an empty one, but keeps its place.
        fs::create_dir(d.join("empty")).unwrap();
        assert_eq!(fp(&r, &d, "a:missing:b"), fp(&r, &d, "a:empty:b"));
        assert_ne!(fp(&r, &d, "a:missing:b").unwrap(), ab);
        // A static root counts by its path and its files' keys; its files are not read.
        let with_static = fp(&r, &d, "a:static").unwrap();
        put(&d.join("x/static"), "S.olean", "s");
        assert_ne!(fp(&r, &d, "a:x/static").unwrap(), with_static);
        put(&d.join("static"), "S.olean", "changed");
        std::thread::sleep(STATIC_RECHECK + Duration::from_millis(50));
        assert_ne!(fp(&r, &d, "a:static").unwrap(), with_static);
        // the toolchain's library is not walked
        let pinned = r.fingerprint_pinned(d.to_str().unwrap(), "a:static", &|abs| abs.ends_with("/static"), &|_| true).unwrap();
        put(&d.join("static"), "S.olean", "changed again");
        std::thread::sleep(STATIC_RECHECK + Duration::from_millis(50));
        assert_eq!(r.fingerprint_pinned(d.to_str().unwrap(), "a:static", &|abs| abs.ends_with("/static"), &|_| true).unwrap(), pinned);
        // No search path at all is a fingerprint too; an empty entry is not.
        assert!(fp(&r, &d, "").is_some());
        assert_eq!((fp(&r, &d, "a::b"), fp(&r, &d, "a:")), (None, None));
        assert_eq!(r.unknown.load(Relaxed), 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_repeat_reads_no_file_and_a_changed_file_is_read_again() {
        let d = scratch("memo");
        let r = RootFingerprints::sized(SLOTS, Duration::ZERO, HELPERS_MAX);
        for i in 0..50 {
            put(&d.join("root"), &format!("P/M{i}.olean"), &format!("module {i}"));
        }
        let first = fp(&r, &d, "root").unwrap();
        assert_eq!((r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed)), (50, 0));
        assert_eq!(fp(&r, &d, "root").unwrap(), first);
        assert_eq!((r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed)), (50, 50));
        // Same size, new content: the times tell.
        std::thread::sleep(Duration::from_millis(20));
        put(&d.join("root"), "P/M7.olean", "MODULE 7");
        let changed = fp(&r, &d, "root").unwrap();
        assert_ne!(changed, first);
        assert_eq!((r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed)), (51, 99));
        // Many threads at once agree, also at a table so small that every write replaces another.
        for slots in [SLOTS, 4] {
            let r = std::sync::Arc::new(RootFingerprints::sized(slots, Duration::ZERO, HELPERS_MAX));
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let (r, d, want) = (r.clone(), d.clone(), changed.clone());
                    std::thread::spawn(move || (0..20).for_each(|_| assert_eq!(fp(&r, &d, "root").unwrap(), want)))
                })
                .collect();
            threads.into_iter().for_each(|t| t.join().unwrap());
            let (hashed, remembered) = (r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed));
            assert_eq!(hashed + remembered, 8 * 20 * 50);
            assert!(if slots == 4 { hashed > 50 * 20 } else { hashed <= 50 * 8 }, "{slots} slots: {hashed} files read");
        }
        // A file changed a moment ago is not remembered: its times may not tell the next change.
        let r = RootFingerprints::new();
        assert_eq!((fp(&r, &d, "root").unwrap(), fp(&r, &d, "root").unwrap()), (changed.clone(), changed));
        assert_eq!((r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed)), (100, 0));
        let _ = fs::remove_dir_all(&d);
    }

    /// `LF_ROOTS_FILES=1500 cargo test --release -p lf-core -- --ignored --nocapture cost_of_a_fingerprint`,
    /// or with `LF_ROOTS_TREE=<dir>` for the tree under `<dir>/root`.
    #[test]
    #[ignore]
    fn cost_of_a_fingerprint() {
        let files: usize = std::env::var("LF_ROOTS_FILES").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
        let given = std::env::var("LF_ROOTS_TREE").ok().map(PathBuf::from);
        let d = given.clone().unwrap_or_else(|| scratch("cost"));
        if given.is_none() {
            let body = "0123456789abcdef".repeat(4096);
            for i in 0..files {
                put(&d.join("root"), &format!("P/D{}/M{i}.olean", i % 20), &format!("{i}{body}"));
            }
        }
        // Listing alone, without a `stat`.
        let t = Instant::now();
        let mut dirs = vec![d.join("root")];
        let mut names = 0;
        while let Some(dir) = dirs.pop() {
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                names += 1;
                if e.file_type().unwrap().is_dir() {
                    dirs.push(e.path());
                }
            }
        }
        println!("listing alone: {names} names, {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
        let ms = |ns: u64| ns as f64 / 1e6;
        for (what, helpers) in [("serial", 0), ("parallel", HELPERS_MAX)] {
            let r = RootFingerprints::sized(SLOTS, Duration::ZERO, helpers);
            let before = cost_on_this_thread();
            let t = Instant::now();
            let first = fp(&r, &d, "root").unwrap();
            let c = cost_on_this_thread().since(before);
            println!(
                "{what}: first sight {:.1} ms ({} files, {} MB hashed; walk {:.1} ms, hash {:.1} ms)",
                t.elapsed().as_secs_f64() * 1e3,
                c.hashed,
                c.bytes >> 20,
                ms(c.walk_ns),
                ms(c.hash_ns)
            );
            let before = cost_on_this_thread();
            let t = Instant::now();
            (0..100).for_each(|_| assert_eq!(fp(&r, &d, "root").unwrap(), first));
            let c = cost_on_this_thread().since(before);
            println!(
                "{what}: a repeat {:.2} ms ({} remembered, walk {:.2} ms)",
                t.elapsed().as_secs_f64() * 10.0,
                c.remembered / 100,
                ms(c.walk_ns) / 100.0
            );
            if helpers > 0 {
                let file = d.join("deps-hashes.bin");
                r.save(&file, &d.join("tmp")).unwrap();
                let again = RootFingerprints::sized(SLOTS, Duration::ZERO, helpers);
                let t = Instant::now();
                let n = again.load(&file).unwrap();
                let loaded = t.elapsed();
                let before = cost_on_this_thread();
                let t = Instant::now();
                assert_eq!(fp(&again, &d, "root").unwrap(), first);
                let c = cost_on_this_thread().since(before);
                println!(
                    "after a restart: loading {n} entries {:.1} ms, first fingerprint {:.2} ms ({} hashed, {} remembered)",
                    loaded.as_secs_f64() * 1e3,
                    t.elapsed().as_secs_f64() * 1e3,
                    c.hashed,
                    c.remembered
                );
                let _ = fs::remove_file(file);
            }
        }
        if given.is_none() {
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn helpers_give_the_fingerprint_of_one_thread() {
        let d = scratch("spread");
        let body = "x".repeat(20 << 10);
        for i in 0..600 {
            put(&d.join("root"), &format!("P/D{}/E{}/M{i}.olean", i % 40, i % 3), &format!("{i}{body}"));
        }
        put(&d.join("root"), "Q.olean", "q");
        let serial = RootFingerprints::sized(SLOTS, Duration::ZERO, 0);
        let parallel = RootFingerprints::sized(SLOTS, Duration::ZERO, HELPERS_MAX);
        let lent = LENT.load(SeqCst);
        let one = fp(&serial, &d, "root").unwrap();
        assert_eq!(fp(&parallel, &d, "root").unwrap(), one);
        assert!(LENT.load(SeqCst) > lent);
        assert_eq!(fp(&parallel, &d, "root").unwrap(), one);
        assert_eq!(fp(&serial, &d, "root").unwrap(), one);
        for r in [&serial, &parallel] {
            assert_eq!((r.files_hashed.load(Relaxed), r.files_remembered.load(Relaxed)), (601, 601));
            assert_eq!(r.bytes_hashed.load(Relaxed), 600 * (20 << 10) + (0..600).map(|i: i32| i.to_string().len() as u64).sum::<u64>() + 1);
        }
        // One changed file changes both alike.
        put(&d.join("root"), "P/D3/E0/M3.olean", "changed");
        let changed = fp(&serial, &d, "root").unwrap();
        assert_ne!(changed, one);
        assert_eq!(fp(&parallel, &d, "root").unwrap(), changed);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_saved_table_stands_in_after_a_restart_while_the_stat_agrees() {
        let d = scratch("saved");
        for i in 0..30 {
            put(&d.join("root"), &format!("P/M{i}.olean"), &format!("module {i}"));
        }
        let file = d.join("deps-hashes.bin");
        let r = RootFingerprints::sized(SLOTS, Duration::ZERO, HELPERS_MAX);
        assert!(!r.save(&file, &d.join("tmp")).unwrap(), "nothing to write yet");
        let first = fp(&r, &d, "root").unwrap();
        assert!(r.save(&file, &d.join("tmp")).unwrap());
        assert!(!r.save(&file, &d.join("tmp")).unwrap(), "written already");

        let again = RootFingerprints::sized(SLOTS, Duration::ZERO, HELPERS_MAX);
        assert_eq!(again.load(&file).unwrap(), 30);
        let before = cost_on_this_thread();
        assert_eq!(fp(&again, &d, "root").unwrap(), first);
        let c = cost_on_this_thread().since(before);
        assert_eq!((c.hashed, c.remembered, c.bytes), (0, 30, 0));

        // Same size, content changed, modification time put back: the change time still tells.
        let path = d.join("root/P/M7.olean");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, "MODULE 7").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        let before = cost_on_this_thread();
        let changed = fp(&again, &d, "root").unwrap();
        assert_ne!(changed, first);
        assert_eq!(cost_on_this_thread().since(before).hashed, 1);

        // A damaged file adds nothing; a missing one is an empty table.
        let mut body = fs::read(&file).unwrap();
        body[20] ^= 1;
        fs::write(&file, &body).unwrap();
        let third = RootFingerprints::sized(SLOTS, Duration::ZERO, HELPERS_MAX);
        assert!(third.load(&file).is_err());
        assert_eq!(third.load(&d.join("none.bin")), Ok(0));
        assert_eq!(fp(&third, &d, "root").unwrap(), changed);
        assert_eq!(third.files_remembered.load(Relaxed), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_changed_a_moment_ago_is_neither_remembered_nor_saved() {
        let d = scratch("unsettled");
        put(&d.join("root"), "A.olean", "a");
        let r = RootFingerprints::new();
        let first = fp(&r, &d, "root").unwrap();
        assert_eq!(fp(&r, &d, "root").unwrap(), first);
        assert_eq!(r.files_hashed.load(Relaxed), 2);
        assert!(!r.save(&d.join("deps-hashes.bin"), &d.join("tmp")).unwrap());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn links_are_followed_and_a_loop_of_links_ends() {
        let d = scratch("links");
        let r = RootFingerprints::new();
        put(&d.join("real"), "A/B.olean", "b");
        put(&d.join("copy"), "A/B.olean", "b");
        std::os::unix::fs::symlink(d.join("real/A"), d.join("linked-A")).unwrap();
        fs::create_dir(d.join("via")).unwrap();
        std::os::unix::fs::symlink(d.join("real/A"), d.join("via/A")).unwrap();
        assert_eq!(fp(&r, &d, "via"), fp(&r, &d, "copy"));
        std::os::unix::fs::symlink(d.join("nowhere"), d.join("copy/dangling.olean")).unwrap();
        assert_eq!(fp(&r, &d, "via"), fp(&r, &d, "copy"));
        fs::create_dir(d.join("loop")).unwrap();
        std::os::unix::fs::symlink(d.join("loop"), d.join("loop/again")).unwrap();
        // The system refuses to follow the link beyond some depth; what it holds up to there counts.
        assert_eq!(fp(&r, &d, "loop"), fp(&r, &d, "loop"));
        assert!(fp(&r, &d, "loop").is_some());
        let _ = fs::remove_dir_all(&d);
    }
}
