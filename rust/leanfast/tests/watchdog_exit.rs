//! Checks in flight when the watchdog ends the server: the next server runs them again and their
//! clients, one over the socket and one over the file transport, get the verdict. The server that
//! ends is a child process (this test binary again) whose engine is watched by the real watchdog,
//! so its exit is the real one: the journal says the watchdog ended it, the restart sign is left, and
//! the process ends with status 75.

mod common;

use common::*;
use leanfastd::watchdog::{self, Settings, Vitals};
use lf_core::engine::Engine;
use lf_core::json::Json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHILD: &str = "LF_TEST_WATCHDOG_CHILD";
const TEST: &str = "checks_in_flight_at_a_watchdog_exit_are_run_again_by_the_next_server_for_both_transports";

/// Unhealthy once both checks have been inside the engine for half a second.
struct FailsWhenBothRun {
    engine: Arc<FakeEngine>,
    since: std::sync::Mutex<Option<Instant>>,
}

impl Vitals for FailsWhenBothRun {
    fn healthy(&self, _: Duration) -> bool {
        let mut since = self.since.lock().unwrap();
        if self.engine.active.load(SeqCst) < 2 {
            return true;
        }
        since.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(500)
    }
    fn import_lock_held(&self) -> Option<Duration> {
        None
    }
    fn killed_threads(&self) -> u64 {
        0
    }
    fn abandoned_threads(&self) -> u64 {
        0
    }
}

/// The child: a server on the parent's socket, spool and store until its watchdog ends it.
fn child(dir: &Path) -> ! {
    let s = Scratch::new();
    let cfg = lf_core::config::Config {
        socket: dir.join("s"),
        spool: Some(dir.join("spool")),
        store: dir.join("store"),
        concurrency: 2,
        bug_dir: Some(dir.join("bugs")),
        ..s.cfg.clone()
    };
    let fake = Arc::new(FakeEngine::default());
    let vitals = Arc::new(FailsWhenBothRun { engine: fake.clone(), since: Default::default() });
    let settings = Settings { period: Duration::from_millis(100), probe_failures: 1, ..Settings::from_config(&cfg) };
    let watched: Arc<dyn Engine> = watchdog::watch(fake, vitals, settings);
    let _server = leanfastd::Server::start(cfg, watched).unwrap();
    std::thread::sleep(Duration::from_secs(60));
    panic!("the watchdog did not end the server");
}

fn bundles(dir: &Path) -> Vec<Json> {
    let Ok(d) = fs::read_dir(dir) else { return Vec::new() };
    d.flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| Json::parse(&fs::read_to_string(e.path().join("bug.json")).unwrap()).unwrap())
        .collect()
}

#[test]
fn checks_in_flight_at_a_watchdog_exit_are_run_again_by_the_next_server_for_both_transports() {
    if let Some(dir) = std::env::var_os(CHILD) {
        child(&PathBuf::from(dir));
    }
    let mut s = Scratch::new();
    s.cfg.concurrency = 2;
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    let mut first = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture", "--test-threads", "1"])
        .env(CHILD, &s.dir)
        .spawn()
        .unwrap();
    wait_for("the first server", || s.cfg.socket.exists());
    let (a_text, b_text) = ("sleep 2000\n-- a\n", "sleep 2000\n-- b\n");
    let (a, b) = (s.file("a.lean", a_text), s.file("b.lean", b_text));
    let over_socket = s.patient_client(30_000).arg(&a).spawn().unwrap();
    let mut c = s.patient_client(30_000);
    c.env("LEANFAST_TRANSPORT", "spool").env("LEANFAST_SPOOL", s.cfg.spool.as_ref().unwrap()).env_remove("LEANFAST_SOCKET").arg(&b);
    let over_spool = c.spawn().unwrap();
    let t0 = Instant::now();
    let ended = loop {
        if let Some(st) = first.try_wait().unwrap() {
            break st;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "the watchdog did not end the first server");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(ended.code(), Some(watchdog::EXIT_RESTART));
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    let want = |name: &str, text: &str| (FakeEngine::output(name, text), Some(0));
    let got = |o: std::process::Child| {
        let r = Ran::from(o.wait_with_output().unwrap());
        (r.stdout, r.code)
    };
    assert_eq!(got(over_socket), want("a.lean", a_text));
    assert_eq!(got(over_spool), want("b.lean", b_text));
    // each ran once in the next server: alone, as a suspect of the end
    assert_eq!(engine.calls.load(SeqCst), 2);
    assert_eq!(engine.max_active.load(SeqCst), 1);
    // and each has a bundle that says the watchdog ended the server with it in flight
    wait_for("the bundles", || bundles(&bugs).len() == 2);
    for j in bundles(&bugs) {
        assert_eq!(j.get("kind").and_then(Json::as_str), Some("watchdog"), "{j}");
    }
    stop(next);
}
