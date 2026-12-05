//! The leanfast server as a library: start it with any `Arc<dyn Engine>`.
//!
//! ```no_run
//! use std::sync::Arc;
//! let cfg = lf_core::config::Config::load("leanfast.json".as_ref()).unwrap();
//! let engine = Arc::new(leanfastd::engines::StockEngine::new(&cfg.stock_lean));
//! leanfastd::serve_until_signal(cfg, engine).unwrap();
//! ```

pub mod audit;
pub mod by_content;
pub mod cli;
pub mod control;
pub mod crashlog;
pub mod engines;
pub mod proc;
pub mod prof;
pub mod quarantine;
mod bundles;
mod sched;
mod server;
mod spool;
pub mod warm;
pub mod watchdog;

pub use sched::{largest_or_longest, newest_check, InFlightInfo, VictimPolicy};
pub use server::{FootprintFn, GiveBack, LiveBytes, Server, ServerOptions, ThreadMemFn, alloc_stats_json};

use lf_core::config::Config;
use lf_core::Engine;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, SeqCst);
}

/// Runs a server until it is told to stop: `shutdown` on the socket, SIGTERM or SIGINT.
pub fn serve_until_signal(cfg: Config, engine: Arc<dyn Engine>) -> std::io::Result<()> {
    serve_until_signal_with(cfg, engine, ServerOptions::default())
}

/// Replaces the default panic hook, which locks stderr, by one that writes the message with a single
/// lock-free write. A check thread that panics, or is stopped while it panics, then holds nothing that
/// another thread could wait for.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("?").to_string();
        lf_core::platform::write_stderr(&format!(
            "{} leanfastd: thread '{name}' panicked: {info}\n",
            lf_core::platform::rfc3339(lf_core::platform::now_ms())
        ));
    }));
}

/// As [`serve_until_signal`], with replaceable policies. Applies the configured niceness to the whole
/// process first.
pub fn serve_until_signal_with(cfg: Config, engine: Arc<dyn Engine>, opts: ServerOptions) -> std::io::Result<()> {
    install_panic_hook();
    if cfg.niceness != 0 && !lf_core::platform::set_niceness(cfg.niceness) {
        lf_core::platform::write_stderr("leanfastd: could not set the configured niceness\n");
    }
    let server = Server::start_with(cfg, engine, opts)?;
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    let mut asked = false;
    while !server.is_stopped() {
        if SIGNALLED.load(SeqCst) && !asked {
            asked = true;
            server.shutdown();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    server.join();
    Ok(())
}
