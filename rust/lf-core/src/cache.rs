//! The whole-file result cache on SSD.
//!
//! Layout under the store root:
//! `objects/ab/cd/<64 hex>` one immutable entry per identity key, `tmp/` for files being written.
//! (`commands/` beside them belongs to the engine; the janitor counts and trims it.)
//! An entry carries its key and a BLAKE3 checksum, so a reader trusts nothing but the bytes it read.
//!
//! Readers ([`lookup`]) open, read and verify a file and never coordinate with anyone. All writes, the
//! in-memory index and eviction belong to one thread, which owns a [`StoreWriter`]. What may stay in
//! the store (size budget, age limit) is decided by that thread's [`crate::janitor::Janitor`].

use crate::identity::{checksum, Key};
use crate::janitor::{AgeScale, Plan, BUCKETS};
use crate::platform;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

const ENTRY_MAGIC: &[u8; 4] = b"LFC1";
const HEADER_LEN: usize = 4 + 32 + 4 + 8 + 8 + 4;
/// Entries are small; accounting uses whole file-system blocks.
const BLOCK: u64 = 4096;
/// How stale the on-disk modification time (the persisted "last used") may get.
const TOUCH_PERSIST_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheEntry {
    pub exit_code: i32,
    /// Shared, not copied, by the answers and the writer: an output can be gigabytes.
    pub stdout: Arc<Vec<u8>>,
    pub stats_json: String,
    pub created_ms: u64,
}

/// The entry's head: everything before the output.
fn entry_head(key: &Key, e: &CacheEntry) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(ENTRY_MAGIC);
    out.extend_from_slice(&key.0);
    out.extend_from_slice(&e.exit_code.to_le_bytes());
    out.extend_from_slice(&e.created_ms.to_le_bytes());
    out.extend_from_slice(&(e.stdout.len() as u64).to_le_bytes());
    out.extend_from_slice(&(e.stats_json.len() as u32).to_le_bytes());
    out
}

/// Writes the entry's file contents, as `encode_entry` makes them, without a copy of the output.
fn write_entry<W: Write>(w: &mut W, key: &Key, e: &CacheEntry) -> io::Result<u64> {
    let head = entry_head(key, e);
    let mut sum = blake3::Hasher::new();
    sum.update(&head);
    sum.update(&e.stdout);
    sum.update(e.stats_json.as_bytes());
    w.write_all(&head)?;
    w.write_all(&e.stdout)?;
    w.write_all(e.stats_json.as_bytes())?;
    w.write_all(sum.finalize().as_bytes())?;
    Ok((head.len() + e.stdout.len() + e.stats_json.len() + 32) as u64)
}

pub fn encode_entry(key: &Key, e: &CacheEntry) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + e.stdout.len() + e.stats_json.len() + 32);
    out.extend_from_slice(&entry_head(key, e));
    out.extend_from_slice(&e.stdout);
    out.extend_from_slice(e.stats_json.as_bytes());
    let sum = checksum(&out);
    out.extend_from_slice(&sum);
    out
}

pub fn decode_entry(key: &Key, bytes: &[u8]) -> Option<CacheEntry> {
    decode_entry_owned(key, bytes.to_vec())
}

/// `decode_entry` of the file's bytes, which become the output: no second copy of it.
fn decode_entry_owned(key: &Key, mut bytes: Vec<u8>) -> Option<CacheEntry> {
    if bytes.len() < HEADER_LEN + 32 || &bytes[..4] != ENTRY_MAGIC || bytes[4..36] != key.0 {
        return None;
    }
    let (body, sum) = bytes.split_at(bytes.len() - 32);
    if checksum(body) != sum {
        return None;
    }
    let exit_code = i32::from_le_bytes(body[36..40].try_into().unwrap());
    let created_ms = u64::from_le_bytes(body[40..48].try_into().unwrap());
    let out_len = u64::from_le_bytes(body[48..56].try_into().unwrap()) as usize;
    let stats_len = u32::from_le_bytes(body[56..60].try_into().unwrap()) as usize;
    if body.len() != HEADER_LEN.checked_add(out_len)?.checked_add(stats_len)? {
        return None;
    }
    let stats_json = String::from_utf8(body[HEADER_LEN + out_len..].to_vec()).ok()?;
    bytes.truncate(HEADER_LEN + out_len);
    bytes.drain(..HEADER_LEN);
    Some(CacheEntry { exit_code, stdout: Arc::new(bytes), stats_json, created_ms })
}

#[derive(Clone, Debug)]
pub struct StoreLayout {
    pub root: PathBuf,
}

impl StoreLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        StoreLayout { root: root.into() }
    }
    pub fn objects(&self) -> PathBuf {
        self.root.join("objects")
    }
    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }
    pub fn verdicts(&self) -> PathBuf {
        self.root.join("verdicts")
    }
    pub fn audit(&self) -> PathBuf {
        self.root.join("audit")
    }
    pub fn object_path(&self, key: &Key) -> PathBuf {
        let hex = key.hex();
        let mut p = self.root.join("objects");
        p.push(&hex[..2]);
        p.push(&hex[2..4]);
        p.push(&hex);
        p
    }
}

pub enum Lookup {
    Hit(CacheEntry),
    Miss,
    /// A file exists but does not verify; the writer thread should remove it.
    Corrupt,
}

/// Reads and verifies the entry for `key`. Takes no lock and never waits for the writer: an entry
/// becomes visible by an atomic rename and is never modified afterwards.
pub fn lookup(layout: &StoreLayout, key: &Key) -> Lookup {
    let mut f = match File::open(layout.object_path(key)) {
        Ok(f) => f,
        Err(_) => return Lookup::Miss,
    };
    // read into a buffer of the file's size: no doubling of a large one as it is read
    let mut bytes = Vec::with_capacity(f.metadata().map(|m| m.len() as usize).unwrap_or(0));
    if f.read_to_end(&mut bytes).is_err() {
        return Lookup::Miss;
    }
    match decode_entry_owned(key, bytes) {
        Some(e) => Lookup::Hit(e),
        None => Lookup::Corrupt,
    }
}

/// Figures published by the writer thread (and hit/miss counts by readers) for `status`.
#[derive(Default)]
pub struct StoreStats {
    pub entries: AtomicU64,
    /// Bytes of the result cache (`objects/`).
    pub bytes: AtomicU64,
    /// What the whole store may hold right now: `min(cap, store + free disk - floor)`.
    pub budget_bytes: AtomicU64,
    pub writes: AtomicU64,
    pub write_errors: AtomicU64,
    /// Entries not written because of a disk warning.
    pub writes_skipped: AtomicU64,
    /// 1 while a disk warning holds writes back.
    pub writes_paused: AtomicU64,
    pub evictions: AtomicU64,
    /// Entries removed because they were not used for the configured time.
    pub expired: AtomicU64,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub corrupt: AtomicU64,
    /// The engine's files (`commands/`) as of the janitor's last complete walk.
    pub tree_files: AtomicU64,
    pub tree_bytes: AtomicU64,
    pub tree_expired: AtomicU64,
    pub tree_evicted: AtomicU64,
    pub tree_tmp_removed: AtomicU64,
    pub tree_errors: AtomicU64,
    /// Complete walks, whether one is under way (0/1), when the last one ended (Unix ms) and how long
    /// it took from first to last step.
    pub walks: AtomicU64,
    pub walking: AtomicU64,
    pub last_walk_end_ms: AtomicU64,
    pub last_walk_took_ms: AtomicU64,
    /// Times the store was found over its limit and an eviction was planned.
    pub over_budget: AtomicU64,
}

struct Meta {
    size: u64,
    last_use_ms: u64,
    persisted_ms: u64,
}

/// The single writer's state: the index of `objects/` and its sizes. Owned by one thread.
pub struct StoreWriter {
    layout: StoreLayout,
    index: HashMap<Key, Meta>,
    bytes: u64,
    fsync: bool,
    /// A disk warning is in force: nothing new is written.
    paused: bool,
    seq: u64,
    stats: Arc<StoreStats>,
}

/// What a file of `len` bytes is counted as: whole blocks, at least one.
pub fn charged(len: u64) -> u64 {
    len.div_ceil(BLOCK).max(1) * BLOCK
}

impl StoreWriter {
    /// Creates the directories, removes leftovers in `tmp/` and indexes the existing entries.
    pub fn open(layout: StoreLayout, fsync: bool, stats: Arc<StoreStats>) -> io::Result<Self> {
        fs::create_dir_all(layout.objects())?;
        fs::create_dir_all(layout.tmp())?;
        if let Ok(rd) = fs::read_dir(layout.tmp()) {
            for e in rd.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        let mut w = StoreWriter { layout, index: HashMap::new(), bytes: 0, fsync, paused: false, seq: 0, stats };
        w.scan();
        w.publish();
        Ok(w)
    }

    fn scan(&mut self) {
        let subdirs = |p: &Path| -> Vec<PathBuf> {
            fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default()
        };
        for l1 in subdirs(&self.layout.objects()) {
            for l2 in subdirs(&l1) {
                let Ok(rd) = fs::read_dir(&l2) else { continue };
                for e in rd.flatten() {
                    let name = e.file_name();
                    let Some(key) = name.to_str().and_then(Key::from_hex) else { continue };
                    let Ok(meta) = e.metadata() else { continue };
                    let used = platform::mtime_ms(&meta);
                    let size = charged(meta.len());
                    self.bytes += size;
                    self.index.insert(key, Meta { size, last_use_ms: used, persisted_ms: used });
                }
            }
        }
    }

    fn publish(&self) {
        self.stats.entries.store(self.index.len() as u64, Relaxed);
        self.stats.bytes.store(self.bytes, Relaxed);
    }

    pub fn layout(&self) -> &StoreLayout {
        &self.layout
    }

    /// While paused, `put` writes nothing.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.stats.writes_paused.store(paused as u64, Relaxed);
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Writes the entry to `tmp/` and renames it into place.
    pub fn put(&mut self, key: &Key, entry: &CacheEntry, now_ms: u64) -> io::Result<()> {
        if self.paused {
            self.stats.writes_skipped.fetch_add(1, Relaxed);
            return Ok(());
        }
        let r = self.write_object(key, entry);
        match &r {
            Ok(len) => {
                let size = charged(*len);
                if let Some(old) = self.index.insert(*key, Meta { size, last_use_ms: now_ms, persisted_ms: now_ms }) {
                    self.bytes -= old.size;
                }
                self.bytes += size;
                self.stats.writes.fetch_add(1, Relaxed);
            }
            Err(_) => {
                self.stats.write_errors.fetch_add(1, Relaxed);
            }
        }
        self.publish();
        r.map(|_| ())
    }

    /// Writes the entry's file and returns its size.
    fn write_object(&mut self, key: &Key, entry: &CacheEntry) -> io::Result<u64> {
        self.seq += 1;
        let tmp = self.layout.tmp().join(format!("{}-{}", std::process::id(), self.seq));
        let result = (|| {
            let mut f = io::BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
            let len = write_entry(&mut f, key, entry)?;
            let f = f.into_inner().map_err(|e| e.into_error())?;
            if self.fsync {
                f.sync_all()?;
            }
            drop(f);
            let dest = self.layout.object_path(key);
            match fs::rename(&tmp, &dest) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(dest.parent().unwrap())?;
                    fs::rename(&tmp, &dest)
                }
                other => other,
            }
            .map(|()| len)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Records a use. The file's modification time is refreshed now and then so recency survives a
    /// restart.
    pub fn touch(&mut self, key: &Key, now_ms: u64) {
        let Some(m) = self.index.get_mut(key) else { return };
        m.last_use_ms = now_ms;
        if now_ms.saturating_sub(m.persisted_ms) >= TOUCH_PERSIST_MS {
            m.persisted_ms = now_ms;
            if let Ok(f) = File::options().write(true).open(self.layout.object_path(key)) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        }
    }

    pub fn remove(&mut self, key: &Key) {
        let _ = fs::remove_file(self.layout.object_path(key));
        if let Some(m) = self.index.remove(key) {
            self.bytes -= m.size;
        }
        self.publish();
    }

    fn drop_entry(&mut self, key: &Key) {
        let _ = fs::remove_file(self.layout.object_path(key));
        if let Some(m) = self.index.remove(key) {
            self.bytes -= m.size;
        }
    }

    /// Removes every entry last used before `before_ms`; returns how many.
    pub fn expire(&mut self, before_ms: u64) -> u64 {
        let old: Vec<Key> = self.index.iter().filter(|(_, m)| m.last_use_ms < before_ms).map(|(k, _)| *k).collect();
        for key in &old {
            self.drop_entry(key);
        }
        self.stats.expired.fetch_add(old.len() as u64, Relaxed);
        self.publish();
        old.len() as u64
    }

    /// Adds this cache's bytes to `into`, by age at `ref_ms`.
    pub fn add_ages(&self, scale: &AgeScale, ref_ms: u64, into: &mut [u64; BUCKETS]) {
        for m in self.index.values() {
            into[scale.bucket(ref_ms.saturating_sub(m.last_use_ms))] += m.size;
        }
    }

    /// Carries out this cache's part of an eviction plan: everything last used at or before
    /// `plan.full_before_ms`, then least recently used first up to `plan.part_before_ms` until
    /// `plan.quota` bytes are gone. Returns the bytes freed and the part of the quota left over.
    pub fn evict(&mut self, plan: &Plan) -> (u64, u64) {
        let mut order: Vec<(u64, Key, u64)> = self
            .index
            .iter()
            .filter(|(_, m)| m.last_use_ms <= plan.part_before_ms.max(plan.full_before_ms))
            .map(|(k, m)| (m.last_use_ms, *k, m.size))
            .collect();
        order.sort_unstable();
        let (mut freed, mut quota) = (0, plan.quota);
        for (used, key, size) in order {
            if used > plan.full_before_ms {
                if quota == 0 {
                    break;
                }
                quota = quota.saturating_sub(size);
            }
            self.drop_entry(&key);
            freed += size;
            self.stats.evictions.fetch_add(1, Relaxed);
        }
        self.publish();
        (freed, quota)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> Key {
        Key(checksum(&[n]))
    }

    fn tmpdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lf-core-{}-{}-{}", name, std::process::id(), platform::now_ms()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    fn entry(n: usize) -> CacheEntry {
        CacheEntry { exit_code: 1, stdout: Arc::new(vec![b'x'; n]), stats_json: "{\"a\":1}".into(), created_ms: 5 }
    }

    #[test]
    fn entry_codec_detects_damage() {
        let k = key(1);
        let e = entry(100);
        let b = encode_entry(&k, &e);
        assert_eq!(decode_entry(&k, &b), Some(e));
        assert_eq!(decode_entry(&key(2), &b), None);
        for i in [0, 10, 40, 70, b.len() - 1] {
            let mut bad = b.clone();
            bad[i] ^= 1;
            assert_eq!(decode_entry(&k, &bad), None, "byte {i}");
        }
        assert_eq!(decode_entry(&k, &b[..b.len() - 1]), None);
    }

    #[test]
    fn put_lookup_reopen() {
        let root = tmpdir("store");
        let layout = StoreLayout::new(&root);
        let stats = Arc::new(StoreStats::default());
        let mut w = StoreWriter::open(layout.clone(), false, stats.clone()).unwrap();
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Miss));
        w.put(&key(1), &entry(10), 1000).unwrap();
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Hit(e) if e == entry(10)));
        assert_eq!(stats.entries.load(Relaxed), 1);
        // A damaged file is reported, not served.
        let p = layout.object_path(&key(1));
        let mut b = fs::read(&p).unwrap();
        b[50] ^= 1;
        fs::write(&p, &b).unwrap();
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Corrupt));
        w.remove(&key(1));
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Miss));
        w.put(&key(2), &entry(10), 2000).unwrap();
        drop(w);
        let w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w.bytes(), BLOCK);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn expiry_and_pause() {
        let root = tmpdir("expire");
        let layout = StoreLayout::new(&root);
        let stats = Arc::new(StoreStats::default());
        let mut w = StoreWriter::open(layout.clone(), false, stats.clone()).unwrap();
        for i in 0..5u8 {
            w.put(&key(i), &entry(10), 1000 * i as u64).unwrap();
        }
        w.touch(&key(0), 9000);
        assert_eq!(w.expire(3000), 2, "entries 1 and 2; entry 0 was used since");
        assert!(matches!(lookup(&layout, &key(0)), Lookup::Hit(_)));
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Miss));
        assert!(matches!(lookup(&layout, &key(3)), Lookup::Hit(_)));
        assert_eq!((w.len(), w.bytes(), stats.expired.load(Relaxed)), (3, 3 * BLOCK, 2));

        w.set_paused(true);
        w.put(&key(9), &entry(10), 9500).unwrap();
        assert!(matches!(lookup(&layout, &key(9)), Lookup::Miss));
        assert_eq!((stats.writes_skipped.load(Relaxed), stats.writes_paused.load(Relaxed)), (1, 1));
        w.set_paused(false);
        w.put(&key(9), &entry(10), 9600).unwrap();
        assert!(matches!(lookup(&layout, &key(9)), Lookup::Hit(_)));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_use_survives_a_restart() {
        let root = tmpdir("used");
        let layout = StoreLayout::new(&root);
        let mut w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        let now = platform::now_ms();
        let week = 7 * 86_400_000;
        w.put(&key(1), &entry(10), now).unwrap();
        w.put(&key(2), &entry(10), now).unwrap();
        drop(w);
        for k in [key(1), key(2)] {
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(now - week - 86_400_000);
            File::options().write(true).open(layout.object_path(&k)).unwrap().set_modified(t).unwrap();
        }
        // Restarted, the store knows them as written eight days ago; one is hit, then it restarts again.
        let mut w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        w.touch(&key(1), now);
        drop(w);
        let mut w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        assert_eq!(w.expire(now - week), 1);
        assert!(matches!(lookup(&layout, &key(1)), Lookup::Hit(_)));
        assert!(matches!(lookup(&layout, &key(2)), Lookup::Miss));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_write_is_counted_and_changes_nothing() {
        // As on a full disk: the entry cannot be written.
        let root = tmpdir("full");
        let layout = StoreLayout::new(&root);
        let stats = Arc::new(StoreStats::default());
        let mut w = StoreWriter::open(layout.clone(), false, stats.clone()).unwrap();
        w.put(&key(1), &entry(10), 1000).unwrap();
        fs::remove_dir_all(layout.tmp()).unwrap();
        fs::write(layout.tmp(), b"").unwrap();
        assert!(w.put(&key(2), &entry(10), 2000).is_err());
        assert_eq!((w.len(), w.bytes(), stats.write_errors.load(Relaxed), stats.writes.load(Relaxed)), (1, BLOCK, 1, 1));
        assert!(matches!(lookup(&layout, &key(2)), Lookup::Miss));
        fs::remove_file(layout.tmp()).unwrap();
        fs::create_dir(layout.tmp()).unwrap();
        w.put(&key(2), &entry(10), 3000).unwrap();
        assert_eq!((w.len(), fs::read_dir(layout.tmp()).unwrap().count()), (2, 0));
        fs::remove_dir_all(&root).unwrap();
    }

    /// How long the writer thread is busy when a quarter of a large result cache expires at once.
    #[test]
    #[ignore]
    fn expiry_of_a_large_result_cache() {
        let n: u32 = std::env::var("LF_CACHE_ENTRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
        let root = tmpdir("bigcache");
        let layout = StoreLayout::new(&root);
        let mut w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        for i in 0..n {
            let k = Key(checksum(&i.to_le_bytes()));
            w.put(&k, &entry(200), if i % 4 == 0 { 1000 } else { 5000 }).unwrap();
        }
        let t = std::time::Instant::now();
        let gone = w.expire(2000);
        println!("{gone} of {n} entries expired in {:.2} s", t.elapsed().as_secs_f64());
        drop(w);
        let t = std::time::Instant::now();
        let w = StoreWriter::open(layout.clone(), false, Arc::default()).unwrap();
        println!("{} entries indexed at start in {:.2} s", w.len(), t.elapsed().as_secs_f64());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn evicts_by_plan_least_recently_used_first() {
        let root = tmpdir("evict");
        let layout = StoreLayout::new(&root);
        let stats = Arc::new(StoreStats::default());
        let mut w = StoreWriter::open(layout.clone(), false, stats.clone()).unwrap();
        for i in 0..10u8 {
            w.put(&key(i), &entry(10), 1000 + i as u64).unwrap();
        }
        w.touch(&key(0), 5000);
        // Everything up to 1002 goes; of the rest up to 1008, two blocks' worth, oldest first.
        let (freed, left) = w.evict(&Plan { full_before_ms: 1002, part_before_ms: 1008, quota: 2 * BLOCK });
        assert_eq!((freed, left), (4 * BLOCK, 0));
        let present: Vec<u8> = (0..10u8).filter(|i| matches!(lookup(&layout, &key(*i)), Lookup::Hit(_))).collect();
        assert_eq!(present, [0, 5, 6, 7, 8, 9]);
        assert_eq!(stats.evictions.load(Relaxed), 4);
        // A quota larger than what the range holds is handed back.
        let (freed, left) = w.evict(&Plan { full_before_ms: 0, part_before_ms: 1006, quota: 5 * BLOCK });
        assert_eq!((freed, left), (2 * BLOCK, 3 * BLOCK));
        assert_eq!(w.len(), 4);
        fs::remove_dir_all(&root).unwrap();
    }
}
