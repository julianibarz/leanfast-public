//! Parking marks of given-up checks. A test binary of its own: the marks are kept by check id for the
//! whole process, and the parallel servers of e2e.rs number their checks from 1 too.

mod common;

use common::*;
use leanfastd::ServerOptions;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

fn with_fake_footprint(s: &Scratch, engine: Arc<FakeEngine>, opts: ServerOptions) -> (leanfastd::Server, Arc<AtomicU64>) {
    let footprint = Arc::new(AtomicU64::new(10));
    let fp = footprint.clone();
    let opts = ServerOptions { footprint: Arc::new(move || Some(fp.load(SeqCst))), ..opts };
    (s.start_with(engine, opts), footprint)
}

fn running_ids(server: &leanfastd::Server) -> Vec<(u64, String)> {
    let st = status(server);
    st.get("checks")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .filter(|c| c.get("state").unwrap().as_str() == Some("running"))
        .map(|c| (c.get("id").unwrap().as_u64().unwrap(), c.get("file").unwrap().as_str().unwrap().to_string()))
        .collect()
}

fn start_in_order(s: &Scratch, server: &leanfastd::Server, files: &[&str]) -> Vec<std::process::Child> {
    let mut out = Vec::new();
    let before = running_ids(server).len();
    for (i, f) in files.iter().enumerate() {
        out.push(s.spawn(&[f]));
        wait_for("the check to start", || running_ids(server).len() == before + i + 1);
    }
    out
}

/// A check that ignores its cancel in its header pass does the import other checks of the header wait
/// for, and cannot be stopped there: unless memory is short it is not given up (given up, it would
/// count toward the watchdog's limit and cost the server its warm state), only left to finish the pass.
/// Past the pass, a check that still runs is given up as any other.
#[test]
fn a_check_past_its_grace_in_its_header_pass_is_left_to_finish_it_not_given_up() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    // Long enough for each check to reach the engine before it on a loaded machine.
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    // The header pass lasts long enough to be seen in it on a loaded machine.
    let f = s.file("hdr.lean", "headerhang 5000\n");
    assert_eq!(s.run(&[&f]), killed(124, "killed: timeout after 1 s"));
    wait_for("the check to be spared", || num(&status(&server), &["counters", "header_spared"]) == 1);
    let id = engine.seen_ids.lock().unwrap()[0];
    assert!(lf_core::threadmem::in_header_pass(id));
    let st = status(&server);
    assert_eq!((num(&st, &["lost_threads"]), engine.kills.load(SeqCst)), (0, 0));
    assert!(!lf_core::threadmem::is_given_up(id));
    // out of its pass, it hangs on (as long again): given up then, its threads marked in the same
    // tick, after the kill, its log line and the crash record (on a loaded machine the test can look
    // in between, so it waits for the mark too)
    wait_for("the check to be given up after its pass", || {
        engine.kills.load(SeqCst) == 1 && lf_core::threadmem::is_given_up(id)
    });
    assert!(!lf_core::threadmem::in_header_pass(id));
    assert_eq!(num(&status(&server), &["quarantine", "added"]), 0, "neither for the timeout nor for being stuck");
    stop(server);
}

/// Under memory pressure a check in its header pass is given up like any other, but its threads are
/// marked for parking (`lf_alloc_slow_hook`) only once it has left the pass.
#[test]
fn a_memory_victim_given_up_in_its_header_pass_is_marked_for_parking_only_after_it() {
    let mut s = Scratch::new();
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 60_000;
    s.cfg.cancel_grace_s = 0.2;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    // The marks are kept by check id for the whole process, and the other test's header check is
    // check 1 too: a first quick check makes this one's header check check 2.
    let w = s.file("w.lean", "sleep 1\n");
    let _ = s.run(&[&w]);
    let a = s.file("hdr.lean", "headerhang 1500\n");
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a, &b]);
    let id = engine.seen_ids.lock().unwrap()[1];
    assert_eq!(id, 2);
    footprint.store(5000, SeqCst);
    wait_for("the thread to be given up", || engine.kills.load(SeqCst) == 1);
    assert!(lf_core::threadmem::in_header_pass(id));
    assert!(!lf_core::threadmem::is_given_up(id), "marked during its header pass");
    wait_for("the mark after the header pass", || lf_core::threadmem::is_given_up(id));
    assert!(!lf_core::threadmem::in_header_pass(id));
    footprint.store(10, SeqCst);
    stop(server);
    for r in running.drain(..) {
        let _ = r.wait_with_output();
    }
}
