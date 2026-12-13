//! leanfastd, one process: the server (sockets, cache, scheduler, kill API) and Lean's elaborator as
//! its check engine, on threads of this process.
//!
//! Same command line and configuration file as the plain `leanfastd` (rust/leanfastd), plus the engine
//! "embedded":
//!   "engine": "embedded"
//!   "store": DIR          the server's result cache; the engine keeps its per-command results in
//!                         DIR/commands
//!   "thread_budget": N    size of Lean's task pool, shared by all checks (0: one per core)
//!   "pipe_sysroot": DIR   toolchain root; default: two levels above "stock_lean"
//!   "watchdog_*"          the engine's watchdog (leanfastd::watchdog): a stuck engine ends the
//!                         process with status 75 and a supervisor starts it again
//!   "deps_by_content"     LEAN_PATH roots outside "static_roots" count by the content of their
//!                         files (leanfastd::by_content), so checks that import from an overlay or
//!                         from a project's build directory are cached too (default true)
//!
//! Standard output of this process belongs to nobody once the engine has started (it is pointed at a
//! sink so that a checked file cannot write into it); everything the server reports goes to stderr.

use leanfastd::by_content::ByContent;
use leanfastd::watchdog::{self, Vitals};
use lf_core::config::Config;
use lf_core::Engine;
use lf_lean::{EmbeddedEngine, RuntimeConfig};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// What the watchdog reads from the engine: atomics, and a probe that gives up after its timeout.
struct LeanVitals(Arc<EmbeddedEngine>);

impl Vitals for LeanVitals {
    fn healthy(&self, timeout: Duration) -> bool {
        self.0.healthy(timeout)
    }

    fn import_lock_held(&self) -> Option<Duration> {
        lf_lean::engine::import_lock_held()
    }

    fn killed_threads(&self) -> u64 {
        self.0.killed_threads()
    }

    fn abandoned_threads(&self) -> u64 {
        self.0.abandoned_threads()
    }
}

fn sysroot(cfg: &Config) -> Option<PathBuf> {
    if let Some(s) = &cfg.pipe_sysroot {
        return Some(PathBuf::from(s));
    }
    // bin/lean -> toolchain root
    let lean = std::fs::canonicalize(&cfg.stock_lean).ok()?;
    Some(lean.parent()?.parent()?.to_path_buf())
}

fn embedded(cfg: &Config) -> Result<Arc<dyn Engine>, String> {
    let mut rc = RuntimeConfig::default();
    if let Some(root) = sysroot(cfg) {
        rc.sysroot = root;
    }
    if cfg.thread_budget > 0 {
        rc.task_workers = cfg.thread_budget as u32;
    }
    // Lean code that looks for the toolchain (`Lean.findSysroot`) must find it here and never start a
    // `lean` process to ask. Set before any other thread exists.
    std::env::set_var("LEAN_SYSROOT", &rc.sysroot);
    std::env::set_var("LEANFAST_SYSROOT", &rc.sysroot);
    // Transparent huge pages. With lr-alloc's live count per check (`allocstat::provider`) every
    // per-check decision rests on live bytes, not on faults, and huge pages stay on: lr-alloc maps
    // 32 MiB regions and asks for huge pages on its spans, and with them off the engine took 35 times
    // the minor faults of stock Lean on heavy files (5b35e: 52k/s against 1.5k/s). Without that count
    // the per-check figures are faults counted by thread (`lf_core::threadmem`), and one fault is one
    // page only without huge pages: off, before the runtime maps its first arena.
    // `LF_KEEP_HUGE_PAGES=1` keeps them in any case, `LF_KEEP_HUGE_PAGES=0` turns them off in any case.
    #[cfg(target_os = "linux")]
    {
        let live = lf_core::allocstat::provider().is_some();
        let keep = match std::env::var("LF_KEEP_HUGE_PAGES").ok().as_deref() {
            Some("0") => false,
            Some(_) => true,
            None => live,
        };
        if keep {
            lf_core::platform::write_stderr(&format!(
                "leanfastd: transparent huge pages kept (system mode {}): per-check memory is {}\n",
                lf_core::threadmem::huge_pages().0,
                if live { "the allocator's live bytes" } else { "counted by faults, and counts less" }
            ));
        } else if !lf_core::threadmem::turn_off_huge_pages() {
            lf_core::platform::write_stderr("leanfastd: transparent huge pages could not be turned off: per-thread memory figures count less\n");
        }
    }
    let rt = lf_lean::runtime::start(rc)?;
    if let Err(why) = lf_lean::threadmem::task_hook() {
        lf_core::platform::write_stderr(&format!("leanfastd: pool tasks are not counted for their check ({why})\n"));
    }
    // `no_retention`: the engine's command states and tactic results hold the checked text; they stay
    // in memory and nothing is written below `STORE/commands`.
    let store = (!cfg.no_retention).then(|| cfg.store.join("commands"));
    if let Some(store) = &store {
        std::fs::create_dir_all(store).map_err(|e| format!("{}: {e}", store.display()))?;
    }
    let engine = Arc::new(EmbeddedEngine::new(store.as_deref())?);
    lf_core::platform::write_stderr(&format!(
        "leanfastd: embedded engine: toolchain {}, {} task workers, check stack {} MiB, commands in {}\n",
        rt.config.sysroot.display(),
        rt.config.task_workers,
        rt.config.thread_stack >> 20,
        store.as_ref().map_or("memory only (no_retention)".to_string(), |s| s.display().to_string())
    ));
    let watched = watchdog::watch(engine.clone(), Arc::new(LeanVitals(engine)), watchdog::Settings::from_config(cfg));
    Ok(ByContent::new(watched, cfg))
}

fn main() {
    leanfastd::cli::run(&|cfg| (cfg.engine == "embedded").then(|| embedded(cfg)))
}
