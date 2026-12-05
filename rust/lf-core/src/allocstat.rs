//! Exact live bytes per check from the runtime's allocator, when it has them.
//!
//! lr-alloc (the runtime's allocator built with the feature `alloc-tags`) counts what each check tag
//! holds (the tag is the check's id, `lean_task_check_set`) and exports:
//!
//! - `uint64_t lr_alloc_live_bytes(uint64_t tag)`: page-granular; an unknown or released tag reads 0.
//!   Measured: 1.03-1.27 times the true live bytes above a few MB. After a thread switches tags the
//!   new tag fills the old tag's current, partly used pages: up to about 1.6 MiB on small pages, up to
//!   8/64/384 MiB on the large span kinds. The total over all tags is exact.
//! - `void lr_alloc_tag_release(uint64_t tag)`: the check is over; its count is dropped.
//!
//! Looked up by name (as `lean_task_check_set` is): a stock runtime (mimalloc) has neither, and the
//! server then scales what threads touched (`leanfastd::sched`). `LF_ALLOC_TAGS=0` ignores them.
//!
//! And its give-back API (`GiveBack`): free memory back to the system on the host's request.

use std::sync::OnceLock;

/// The two functions of lr-alloc's per-tag count.
#[derive(Clone, Copy)]
pub struct Provider {
    pub live_bytes: extern "C" fn(u64) -> u64,
    pub tag_release: extern "C" fn(u64),
}

static FOUND: OnceLock<Option<Provider>> = OnceLock::new();

/// The runtime's per-tag count, if the process has one (looked up once).
pub fn provider() -> Option<Provider> {
    *FOUND.get_or_init(lookup)
}

#[cfg(unix)]
fn lookup() -> Option<Provider> {
    if std::env::var_os("LF_ALLOC_TAGS").is_some_and(|v| v == "0") {
        return None;
    }
    // SAFETY: lookups by name; the signatures are those lr-alloc exports.
    unsafe {
        let live = libc::dlsym(libc::RTLD_DEFAULT, c"lr_alloc_live_bytes".as_ptr());
        let release = libc::dlsym(libc::RTLD_DEFAULT, c"lr_alloc_tag_release".as_ptr());
        if live.is_null() || release.is_null() {
            return None;
        }
        Some(Provider { live_bytes: std::mem::transmute::<*mut libc::c_void, extern "C" fn(u64) -> u64>(live), tag_release: std::mem::transmute::<*mut libc::c_void, extern "C" fn(u64)>(release) })
    }
}

#[cfg(not(unix))]
fn lookup() -> Option<Provider> {
    None
}

/// Tags whose release waits for an engine's reclaim of them (`embed::reclaim`, contract E5: a release
/// before the reclaim would make it a no-op). The flag says whether a release came meanwhile.
static HELD: std::sync::Mutex<Vec<(u64, bool)>> = std::sync::Mutex::new(Vec::new());

fn held() -> std::sync::MutexGuard<'static, Vec<(u64, bool)>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// The tag's release waits until `end_hold(tag)`.
pub fn hold_release(tag: u64) {
    let mut h = held();
    if !h.iter().any(|(t, _)| *t == tag) {
        h.push((tag, false));
    }
}

/// Whether the tag's release is held: an engine's reclaim of it is queued and has not answered yet
/// (it answers when it has run, or after its retries while a thread of the tag still runs).
pub fn release_held(tag: u64) -> bool {
    held().iter().any(|(t, _)| *t == tag)
}

/// The hold on the tag ends; a release that came meanwhile goes ahead now.
pub fn end_hold(tag: u64) {
    let wanted = {
        let mut h = held();
        match h.iter().position(|(t, _)| *t == tag) {
            Some(i) => h.swap_remove(i).1,
            None => false,
        }
    };
    if wanted {
        if let Some(p) = provider() {
            (p.tag_release)(tag);
        }
    }
}

/// `lr_alloc_live_bytes(tag)`, if the process has it.
pub fn live_bytes(tag: u64) -> Option<u64> {
    provider().map(|p| (p.live_bytes)(tag))
}

/// `lr_alloc_stats` in one line, MB, for a log: the allocator as a whole around an event (a reclaim).
pub fn stats_line(s: &Stats, full: bool) -> String {
    let mb = |b: u64| b >> 20;
    let mut out = format!(
        "committed {} MB, resident at most {} MB, free {} MB, purged {} MB, large live {} MB, large cached {} MB",
        mb(s.committed),
        mb(s.resident),
        mb(s.free()),
        mb(s.purged),
        mb(s.large_live),
        mb(s.large_cache)
    );
    if full {
        out += &format!(
            ", live {} MB, free in used pages {} MB ({} MB waiting for their owner), pages current {} MB, partial {} MB, full {} MB, abandoned {} MB ({} MB live)",
            mb(s.live),
            mb(s.free_in_use),
            mb(s.remote_wait),
            mb(s.pages_current),
            mb(s.pages_partial),
            mb(s.pages_full),
            mb(s.pages_abandoned),
            mb(s.abandoned_live)
        );
    }
    out
}

/// `lr_alloc_tag_release(tag)`, or later when the tag is held (`hold_release`).
pub fn release(tag: u64) {
    {
        let mut h = held();
        if let Some(e) = h.iter_mut().find(|(t, _)| *t == tag) {
            e.1 = true;
            return;
        }
    }
    if let Some(p) = provider() {
        (p.tag_release)(tag);
    }
}

/// lr-alloc's `lr_alloc_stats_t` (crates/lr-alloc/link/lr_alloc.h), in bytes but for the counts noted.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    /// Pages handed out by the span bumps, plus live and cached mappings above 2 MiB.
    pub committed: u64,
    /// An upper bound: committed less what was given back.
    pub resident: u64,
    /// Retired pages in the global stacks.
    pub free_global: u64,
    /// Retired pages in the heaps' page caches.
    pub free_heaps: u64,
    /// Pages given back and not reused since.
    pub purged: u64,
    /// Live blocks above 2 MiB (their mappings).
    pub large_live: u64,
    /// The cache of large mappings.
    pub large_cache: u64,
    /// Given back since the start (purge and trim).
    pub released_total: u64,
    pub purge_runs: u64,
    /// madvise and munmap calls of the purge.
    pub purge_syscalls: u64,
    // Filled only when the runtime's struct reaches past `purge_syscalls` (runtime 89cba33 on): a walk
    // of every page header not given back (a few ms per GB in use) and glibc's mallinfo2.
    /// Live blocks.
    pub live: u64,
    /// Free blocks inside pages that hold live blocks.
    pub free_in_use: u64,
    /// Of which freed by other threads into owned pages, waiting for the owner.
    pub remote_wait: u64,
    /// Pages in use by state (whole page sizes).
    pub pages_current: u64,
    pub pages_partial: u64,
    pub pages_full: u64,
    /// Of exited or parked threads.
    pub pages_abandoned: u64,
    /// Live blocks in abandoned pages.
    pub abandoned_live: u64,
    /// The never-carved part of the pages in use (mostly not resident).
    pub uncarved: u64,
    /// Free pages the last purge kept: not unused for `LR_ALLOC_PURGE_MS` yet.
    pub young: u64,
    /// Free pages unused that long whose 2 MiB chunk is in use (until the split age).
    pub pinned: u64,
    /// A count: pages given back alone (the split rule) since the start.
    pub split_pages: u64,
    /// glibc malloc: arenas and mmapped chunks (C++ new, Rust's System allocator, GMP).
    pub glibc_os: u64,
    pub glibc_used: u64,
    /// Free inside glibc's arenas (resident unless malloc_trim gave it back).
    pub glibc_free: u64,
    /// A count: rounds of the purge thread.
    pub ticker_runs: u64,
    /// 0 not started, 1 asleep, 2 awake, 3 off.
    pub ticker_state: u64,
}

/// The bytes of the first ten fields: what a runtime before 89cba33 fills.
pub const STATS_BASE: usize = 10 * 8;

impl Stats {
    /// Free in the allocator, not given back: the retired pages and the cache of large mappings.
    pub fn free(&self) -> u64 {
        self.free_global + self.free_heaps + self.large_cache
    }
}

/// lr-alloc's give-back API (lr_alloc.h, runtime docs/alloc.md "Giving memory back"), looked up by
/// name like `Provider`: a stock runtime (mimalloc) or an lr-alloc without it has none, and nothing
/// is given back on request. `LF_ALLOC_GIVEBACK=0` ignores it.
///
/// - `trim(max)`: every free page now, whatever its age (the caller's own heap collected first);
///   returns the bytes advised or unmapped, an upper bound of the drop in RSS. Waits for a purge that
///   runs (short). For memory pressure and idle time.
/// - `purge()`: the delayed purge now (pages unused for longer than `LR_ALLOC_PURGE_MS`): for a host
///   whose threads are all idle, about every half of that delay.
/// - `stats()`: a snapshot of the counters, read without stopping anyone.
/// - `thread_abandon()`: the calling thread's heap is torn down now, as at its exit, for a thread that
///   blocks for good. Never from a signal handler, nor from anything the allocator calls (the
///   allocation hook): the interrupted or calling allocator code goes on with the heap.
#[derive(Clone, Copy)]
pub struct GiveBack {
    trim: extern "C" fn(usize) -> usize,
    purge: extern "C" fn() -> usize,
    stats: extern "C" fn(*mut Stats, usize) -> usize,
    thread_abandon: extern "C" fn(),
}

impl GiveBack {
    pub fn trim(&self, max_bytes: usize) -> u64 {
        (self.trim)(max_bytes) as u64
    }

    pub fn purge(&self) -> u64 {
        (self.purge)() as u64
    }

    /// The counters, and whether the runtime filled the whole struct (true) or only the first ten
    /// fields (an older runtime: the rest stay 0). `None` for any other length.
    pub fn stats(&self) -> Option<(Stats, bool)> {
        let mut s = Stats::default();
        let n = (self.stats)(&mut s, std::mem::size_of::<Stats>());
        filled(s, n)
    }

    pub fn thread_abandon(&self) {
        (self.thread_abandon)()
    }
}

fn filled(s: Stats, n: usize) -> Option<(Stats, bool)> {
    if n == std::mem::size_of::<Stats>() {
        Some((s, true))
    } else if n == STATS_BASE {
        Some((s, false))
    } else {
        None
    }
}

static GIVE_BACK: OnceLock<Option<GiveBack>> = OnceLock::new();

/// The runtime's give-back API, if the process has it (looked up once).
pub fn give_back() -> Option<GiveBack> {
    *GIVE_BACK.get_or_init(lookup_give_back)
}

#[cfg(unix)]
fn lookup_give_back() -> Option<GiveBack> {
    if std::env::var_os("LF_ALLOC_GIVEBACK").is_some_and(|v| v == "0") {
        return None;
    }
    // SAFETY: lookups by name; the signatures are those of lr_alloc.h.
    unsafe {
        let sym = |n: &std::ffi::CStr| libc::dlsym(libc::RTLD_DEFAULT, n.as_ptr());
        let (trim, purge, stats, abandon) =
            (sym(c"lr_alloc_trim"), sym(c"lr_alloc_purge"), sym(c"lr_alloc_stats"), sym(c"lr_alloc_thread_abandon"));
        if [trim, purge, stats, abandon].iter().any(|p| p.is_null()) {
            return None;
        }
        Some(GiveBack {
            trim: std::mem::transmute::<*mut libc::c_void, extern "C" fn(usize) -> usize>(trim),
            purge: std::mem::transmute::<*mut libc::c_void, extern "C" fn() -> usize>(purge),
            stats: std::mem::transmute::<*mut libc::c_void, extern "C" fn(*mut Stats, usize) -> usize>(stats),
            thread_abandon: std::mem::transmute::<*mut libc::c_void, extern "C" fn()>(abandon),
        })
    }
}

#[cfg(not(unix))]
fn lookup_give_back() -> Option<GiveBack> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_process_without_lr_alloc_has_no_provider() {
        // the test binary links no Lean runtime
        assert!(super::provider().is_none());
        assert!(super::give_back().is_none());
    }

    #[test]
    fn the_stats_have_the_layout_of_lr_alloc_h() {
        // 27 uint64_t, in the header's order (runtime 89cba33); the first ten are the older layout
        assert_eq!(std::mem::size_of::<super::Stats>(), 27 * 8);
        assert_eq!(std::mem::offset_of!(super::Stats, live), super::STATS_BASE);
        assert_eq!(std::mem::offset_of!(super::Stats, ticker_state), 26 * 8);
        let s = super::Stats { free_global: 1, free_heaps: 2, large_cache: 4, ..Default::default() };
        assert_eq!(s.free(), 7);
        assert_eq!(super::filled(s, 27 * 8), Some((s, true)));
        assert_eq!(super::filled(s, 80), Some((s, false)));
        assert_eq!(super::filled(s, 40), None);
    }

    #[test]
    fn a_held_tag_keeps_its_release_until_the_hold_ends() {
        let wanted = |t| super::held().iter().find(|(x, _)| *x == t).map(|e| e.1);
        super::hold_release(901);
        assert_eq!(wanted(901), Some(false));
        super::release(901);
        assert_eq!(wanted(901), Some(true));
        super::release(902); // not held: straight through
        assert_eq!(wanted(902), None);
        super::end_hold(901);
        assert_eq!(wanted(901), None);
        super::end_hold(901); // twice: nothing
    }
}
