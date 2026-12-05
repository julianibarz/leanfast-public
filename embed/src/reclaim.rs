//! The engine's side of lr-alloc's wholesale reclaim of a stopped check's memory (runtime c18833c,
//! `crates/lr-alloc/include/lr_alloc_reclaim.h`, contract in runtime/docs/reclaim.md section 6).
//!
//! On when the runtime has the functions (leanrt feature `tag-reclaim`; looked up by name, so every
//! other runtime works as before); `LF_TAG_RECLAIM=0` turns it off. It needs the IR interpreter fix
//! for hazard H1 (the native symbol cache keeps a check's names unmarked) and H16 in libleancpp.a.
//! That libleancpp names itself: `uint8_t lean_lf_reclaim_safe_v1(void)` returns 1 (its own archive
//! member, plain and native builds; stage rc-p7-once-nat-kc5-reclaim2 on). Without it, or with
//! another answer, reclaim stays off and the engine logs why: a tag-reclaim leanrt linked with an
//! older libleancpp (rc-p7-once-nat-kc5-reclaim had the fixes but not yet the marker) reclaims nothing.
//!
//! How the engine keeps the contract:
//! - E1: every tag change goes through the runtime's `lean_task_check_set` (`threadmem::work_for`),
//!   lr-tasks' own entry, which switches the allocator's heap; with reclaim on, the in-memory task hook
//!   of the stock runtime is never in use (`enabled` requires the runtime's tag).
//! - E2: the stop handler's Park mode calls `lr_alloc_thread_parked` before it pauses for good
//!   (`thread_parked`, async-signal safe); Escape and Exit end the thread. A check whose thread did not
//!   end normally is reclaimed by the engine's memory thread after it forgot the check's states
//!   (`Pending`), again while the runtime answers RUNNING (a thread of the tag still runs: the reaper
//!   or the allocator's park stops it later), for at most `RETRY_FOR`.
//! - E3: the check's result is consumed on its own thread and a stopped check has none; its stream
//!   regions are on its own (parked or ended) thread; the engine's kept states go through `forget`.
//! - E4: the check's cancel token is set before it is stopped: its tasks see the cancellation; a queued
//!   one that runs anyway is memory-safe (reclaim.md section 4).
//! - E5: tags are check ids, never 0 and never reused in a process; a tag waiting for its reclaim is
//!   held from `lr_alloc_tag_release` (`lf_core::allocstat::hold_release`), and released after it.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// lr_alloc_reclaim_stats (lr_alloc_reclaim.h), in its order.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub heaps_active: u64,
    pub heaps_idle: u64,
    pub heaps_parked_other: u64,
    pub pages_swept: u64,
    pub pages_emptied: u64,
    pub blocks_freed: u64,
    pub bytes_freed: u64,
    pub blocks_kept: u64,
    pub bytes_madvised: u64,
    pub large_freed: u64,
    pub large_kept: u64,
    pub heaps_skipped: u64,
    pub abandoned_swept: u64,
}

pub const TAG0: i32 = -1;
pub const IMPURE: i32 = -2;
pub const RUNNING: i32 = -3;

/// How long a reclaim is tried again while the runtime answers RUNNING.
pub const RETRY_FOR: Duration = Duration::from_secs(120);

static PARKED: AtomicUsize = AtomicUsize::new(0);
static RECLAIM: AtomicUsize = AtomicUsize::new(0);
static IMPURE_FN: AtomicUsize = AtomicUsize::new(0);
/// `uint64_t lr_alloc_tag_residue(uint64_t tag)` (stage reclaim8 on; absent before): what a reclaimed
/// tag still holds (blocks the sweep may not free and the pages they keep), `u64::MAX` for all of them.
static RESIDUE_FN: AtomicUsize = AtomicUsize::new(0);

pub static RECLAIMS: AtomicU64 = AtomicU64::new(0);
pub static BYTES_FREED: AtomicU64 = AtomicU64::new(0);
pub static BYTES_MADVISED: AtomicU64 = AtomicU64::new(0);
pub static RETRIES: AtomicU64 = AtomicU64::new(0);
pub static REFUSED: AtomicU64 = AtomicU64::new(0);
pub static TIMED_OUT: AtomicU64 = AtomicU64::new(0);

/// Why reclaim is off although the runtime has it (for status), once `install` decided.
static OFF_WHY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The libleancpp marker of the H1 and H16 fixes.
const SAFE_MARKER: &std::ffi::CStr = c"lean_lf_reclaim_safe_v1";

/// Before Lean starts: looks the functions up unless `LF_TAG_RECLAIM=0`, when the runtime keeps the
/// check tag itself (`runtime_tag`: lr-tasks' `lean_task_check_set`, E1).
pub fn install(runtime_tag: bool) {
    if switched_off() || !runtime_tag {
        return;
    }
    // SAFETY: lookups by name; the signatures are those of lr_alloc_reclaim.h.
    unsafe {
        let sym = |n: &std::ffi::CStr| libc::dlsym(libc::RTLD_DEFAULT, n.as_ptr());
        let (parked, reclaim, impure) = (sym(c"lr_alloc_thread_parked"), sym(c"lr_alloc_tag_reclaim"), sym(c"lr_alloc_reclaim_impure"));
        if parked.is_null() || reclaim.is_null() || impure.is_null() {
            return;
        }
        // SAFETY: `uint8_t lean_lf_reclaim_safe_v1(void)`, the libleancpp marker.
        let marker = sym(SAFE_MARKER);
        let answer = (!marker.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, extern "C" fn() -> u8>(marker)());
        if let Some(why) = unsafe_libleancpp(answer) {
            crate::engine::engine_log(&format!("tag reclaim off: {why}"));
            let _ = OFF_WHY.set(why);
            return;
        }
        PARKED.store(parked as usize, SeqCst);
        IMPURE_FN.store(impure as usize, SeqCst);
        RESIDUE_FN.store(sym(c"lr_alloc_tag_residue") as usize, SeqCst);
        RECLAIM.store(reclaim as usize, SeqCst);
    }
}

/// Why the libleancpp is not known to be safe for reclaim, from the marker's answer (`None`: no
/// marker); `None` when it answered 1.
fn unsafe_libleancpp(answer: Option<u8>) -> Option<String> {
    let m = SAFE_MARKER.to_str().unwrap_or("?");
    match answer {
        Some(1) => None,
        None => Some(format!(
            "the runtime has it, but libleancpp has no {m}, so it is not known to carry the H1/H16 fixes (link the native/libleancpp.a of stage rc-p7-once-nat-kc5-reclaim2 or later)"
        )),
        Some(v) => Some(format!("the runtime has it, but libleancpp's {m} answered {v}, not 1")),
    }
}

/// `LF_TAG_RECLAIM=0`.
fn switched_off() -> bool {
    std::env::var_os("LF_TAG_RECLAIM").is_some_and(|v| v == "0")
}

/// Whether reclaim is on.
pub fn enabled() -> bool {
    RECLAIM.load(SeqCst) != 0
}

/// The calling thread parks for good (E2). Async-signal safe: one atomic load and the runtime's call.
pub fn thread_parked() {
    let f = PARKED.load(SeqCst);
    if f != 0 {
        // SAFETY: `void lr_alloc_thread_parked(void)`, async-signal safe (lr_alloc_reclaim.h).
        let f: extern "C" fn() = unsafe { std::mem::transmute(f) };
        f();
    }
}

/// `lr_alloc_reclaim_impure()`: 0 when reclaim is exact.
pub fn impure() -> u64 {
    match IMPURE_FN.load(SeqCst) {
        0 => 0,
        f => {
            // SAFETY: `uint64_t lr_alloc_reclaim_impure(void)`.
            let f: extern "C" fn() -> u64 = unsafe { std::mem::transmute(f) };
            f()
        }
    }
}

/// `lr_alloc_tag_residue(tag)` (`u64::MAX`: every reclaimed tag), when the runtime has it.
pub fn residue(tag: u64) -> Option<u64> {
    match RESIDUE_FN.load(SeqCst) {
        0 => None,
        f => {
            // SAFETY: `uint64_t lr_alloc_tag_residue(uint64_t)`.
            let f: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(f) };
            Some(f(tag))
        }
    }
}

/// `lr_alloc_tag_reclaim(tag)`: `Ok` with its figures, or the runtime's negative code.
pub fn reclaim(tag: u64) -> Result<Stats, i32> {
    let f = RECLAIM.load(SeqCst);
    if f == 0 || tag == 0 {
        return Err(TAG0);
    }
    let mut s = Stats::default();
    // SAFETY: `int lr_alloc_tag_reclaim(uint64_t, lr_alloc_reclaim_stats *)`.
    let f: extern "C" fn(u64, *mut Stats) -> i32 = unsafe { std::mem::transmute(f) };
    match f(tag, &mut s) {
        0 => Ok(s),
        e => Err(e),
    }
}

/// A check waiting for its reclaim, on the memory thread.
pub struct Pending {
    pub id: u64,
    pub file: String,
    pub since: Instant,
    pub tries: u32,
}

/// What became of one try.
pub enum Tried {
    Done(String),
    Again,
    Failed(String),
}

impl Pending {
    pub fn new(id: u64, file: &str) -> Pending {
        lf_core::allocstat::hold_release(id);
        Pending { id, file: file.to_string(), since: Instant::now(), tries: 0 }
    }

    /// One try; on an end (done or failed) the tag's release goes ahead (`allocstat::end_hold`).
    pub fn try_now(&mut self) -> Tried {
        self.tries += 1;
        // the tag's live count and the allocator's figures around the reclaim, for its log line: what
        // the per-check count said it held against what the reclaim found (soak rc9b, lf-bench-3b:
        // 12.5 GB counted, 3.3 GB of pages swept)
        let figures = || {
            let live = lf_core::allocstat::live_bytes(self.id);
            let other = lf_core::allocstat::live_bytes(u64::MAX);
            let stats = lf_core::allocstat::give_back().and_then(|g| g.stats());
            (live, other, stats)
        };
        let before = figures();
        let t0 = Instant::now();
        let r = reclaim(self.id);
        let took = t0.elapsed();
        let end = |s: Tried| {
            lf_core::allocstat::end_hold(self.id);
            s
        };
        type Figures = (Option<u64>, Option<u64>, Option<(lf_core::allocstat::Stats, bool)>);
        let around = |before: Figures| {
            let after = figures();
            let mb = |b: Option<u64>| b.map_or("unknown".to_string(), |b| format!("{} MB", b >> 20));
            let stats = |s: &Option<(lf_core::allocstat::Stats, bool)>| s.as_ref().map_or("unknown".to_string(), |(s, full)| lf_core::allocstat::stats_line(s, *full));
            // the tag's count reads 0 once its slot is released after the reclaim: the figure before it
            // is the one that says what the count charged
            // what the reclaim had to keep stays charged to its tag (reclaim8 on), part of all other
            // tags until those pages retire
            let residue = match (residue(self.id), residue(u64::MAX)) {
                (Some(t), Some(all)) => format!("; residue kept by the reclaim {} MB, of all reclaimed checks {} MB", t >> 20, all >> 20),
                _ => String::new(),
            };
            format!(
                "; its tag's live count {} before, {} after; all other tags {} before, {} after{residue}; the allocator before: {}; after: {}",
                mb(before.0),
                mb(after.0),
                mb(before.1),
                mb(after.1),
                stats(&before.2),
                stats(&after.2)
            )
        };
        match r {
            Ok(s) => {
                let around = around(before);
                RECLAIMS.fetch_add(1, SeqCst);
                BYTES_FREED.fetch_add(s.bytes_freed, SeqCst);
                BYTES_MADVISED.fetch_add(s.bytes_madvised, SeqCst);
                end(Tried::Done(format!(
                    "check {} ({}): its memory was reclaimed after {} tries in {:.1} s: {} MB in {} blocks freed ({} kept), {} of {} pages emptied, {} MB given back, {} large blocks freed, {} heaps ({} active, {} idle, {} skipped), {} abandoned pages swept; {} ms",
                    self.id,
                    self.file,
                    self.tries,
                    self.since.elapsed().as_secs_f64(),
                    s.bytes_freed >> 20,
                    s.blocks_freed,
                    s.blocks_kept,
                    s.pages_emptied,
                    s.pages_swept,
                    s.bytes_madvised >> 20,
                    s.large_freed,
                    s.heaps_active + s.heaps_idle,
                    s.heaps_active,
                    s.heaps_idle,
                    s.heaps_skipped,
                    s.abandoned_swept,
                    took.as_millis()
                ) + &around))
            }
            Err(RUNNING) if self.since.elapsed() < RETRY_FOR => {
                RETRIES.fetch_add(1, SeqCst);
                Tried::Again
            }
            Err(RUNNING) => {
                TIMED_OUT.fetch_add(1, SeqCst);
                end(Tried::Failed(format!(
                    "check {} ({}): not reclaimed: a thread of it still ran after {:.0} s ({} tries); its memory stays",
                    self.id,
                    self.file,
                    self.since.elapsed().as_secs_f64(),
                    self.tries
                )))
            }
            Err(e) => {
                REFUSED.fetch_add(1, SeqCst);
                let why = match e {
                    TAG0 => "tag 0".to_string(),
                    IMPURE => format!("the allocator lost an exactness guarantee (lr_alloc_reclaim_impure {:#x})", impure()),
                    e => format!("code {e}"),
                };
                end(Tried::Failed(format!("check {} ({}): not reclaimed: {why}; its memory stays", self.id, self.file)))
            }
        }
    }
}

/// Checks queued for a reclaim because they returned after their cancel while threads of Lean's pool
/// still worked for them (`EmbeddedEngine::check`).
pub static ORPHANS: AtomicU64 = AtomicU64::new(0);

/// Checks reclaimed because they returned after their cancel with nothing of them running, while
/// their tag still held memory (an interrupted evaluation's values; `EmbeddedEngine::check`).
pub static LEFT_AFTER_CANCEL_RECLAIMS: AtomicU64 = AtomicU64::new(0);

/// `lr_alloc_live_bytes` of the tag and of every other tag together (`OTHER`, `u64::MAX`), for the log:
/// page-granular, so a half torn-down check reads 2-4 times its objects' bytes (still memory it holds).
pub fn tag_figures(tag: u64) -> String {
    let mb = |b: Option<u64>| b.map_or("unknown".to_string(), |b| format!("{} MB", b >> 20));
    format!(
        "its tag's live count {}, all other tags {}{}",
        mb(lf_core::allocstat::live_bytes(tag)),
        mb(lf_core::allocstat::live_bytes(u64::MAX)),
        residue(u64::MAX).map(|r| format!(" (of which reclaimed checks' residue {} MB)", r >> 20)).unwrap_or_default()
    )
}

/// For the engine's status.
pub fn json() -> String {
    format!(
        "{{\"enabled\":{},{}{}\"orphans\":{},\"left_after_cancel\":{},\"reclaims\":{},\"bytes_freed\":{},\"bytes_madvised\":{},\"retries\":{},\"refused\":{},\"timed_out\":{},\"impure\":{}}}",
        enabled(),
        OFF_WHY.get().map(|w| format!("\"off\":{},", lf_core::json::Json::from(w.as_str()))).unwrap_or_default(),
        residue(u64::MAX).map(|r| format!("\"residue_bytes\":{r},")).unwrap_or_default(),
        ORPHANS.load(SeqCst),
        LEFT_AFTER_CANCEL_RECLAIMS.load(SeqCst),
        RECLAIMS.load(SeqCst),
        BYTES_FREED.load(SeqCst),
        BYTES_MADVISED.load(SeqCst),
        RETRIES.load(SeqCst),
        REFUSED.load(SeqCst),
        TIMED_OUT.load(SeqCst),
        impure()
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_stats_have_the_layout_of_the_header() {
        // thirteen uint64_t
        assert_eq!(std::mem::size_of::<super::Stats>(), 13 * 8);
    }

    #[test]
    fn off_with_the_switch_at_0_or_without_the_runtime_s_tag() {
        // the only test that touches the variable
        std::env::set_var("LF_TAG_RECLAIM", "0");
        assert!(super::switched_off());
        super::install(true);
        assert!(!super::enabled());
        std::env::remove_var("LF_TAG_RECLAIM");
        assert!(!super::switched_off());
        super::install(false);
        assert!(!super::enabled());
        assert_eq!(super::reclaim(5).err(), Some(super::TAG0));
        // no runtime function: nothing to call, and no fault
        super::thread_parked();
    }

    #[test]
    fn on_only_with_the_libleancpp_marker_answering_1() {
        assert_eq!(super::unsafe_libleancpp(Some(1)), None);
        let none = super::unsafe_libleancpp(None).unwrap();
        assert!(none.contains("no lean_lf_reclaim_safe_v1") && none.contains("H1/H16"), "{none}");
        assert!(super::unsafe_libleancpp(Some(0)).unwrap().contains("answered 0, not 1"));
        assert!(super::unsafe_libleancpp(Some(2)).is_some());
        // the test binary links no libleancpp: no marker
        assert!(unsafe { libc::dlsym(libc::RTLD_DEFAULT, super::SAFE_MARKER.as_ptr()) }.is_null());
    }
}
