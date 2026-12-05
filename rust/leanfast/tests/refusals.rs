//! Refused stops of given-up checks in status and the log. A test binary of its own: the threads of
//! checks are tagged by check id for the whole process, and the log lines it reads are the process's.

mod common;

use common::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

/// A given-up check whose threads go on working while the engine's stop signals are refused is shown
/// in `health.stop_refused` once it has refused enough of them for long enough, with the reasons and
/// where its threads are, and gets one line in the log; it leaves status when its threads end.
#[test]
fn a_given_up_check_whose_stop_is_refused_shows_its_reasons_and_threads_once_in_the_log() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("refuses.lean", "taggedhang 9000\n");
    assert_eq!(s.run(&[&f]), killed(124, "killed: timeout after 1 s"));
    wait_for("the check to be given up", || engine.kills.load(SeqCst) == 1);
    let id = engine.seen_ids.lock().unwrap()[0];
    // the engine's stop signals, refused: as its counts grow while the reaper tries
    let done = Arc::new(AtomicBool::new(false));
    let bump = {
        let (engine, done) = (engine.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(SeqCst) {
                engine.refusals[0].fetch_add(5, SeqCst);
                engine.refusals[2].fetch_add(1, SeqCst);
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let row = || {
        let st = status(&server);
        let rows = st.get("health").unwrap().get("stop_refused").unwrap().as_arr().unwrap().to_vec();
        rows.into_iter().find(|r| r.get("id").and_then(|v| v.as_u64()) == Some(id))
    };
    // shown no sooner than 5 s after the give-up
    let t0 = std::time::Instant::now();
    while row().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(9), "the check was not shown as refusing its stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    let r = row().unwrap();
    assert!(r.get("given_up_s").unwrap().as_f64().unwrap() >= 5.0, "{r}");
    assert!(num(&r, &["refusals"]) >= 20, "{r}");
    assert!(num(&r, &["by_reason", "outside Lean's code"]) > num(&r, &["by_reason", "reference window"]), "{r}");
    assert!(num(&r, &["by_reason", "reference window"]) > 0, "{r}");
    assert_eq!(num(&r, &["shared_with"]), 0, "{r}");
    assert_eq!(r.get("file").unwrap().as_str(), Some("refuses.lean"));
    let threads = r.get("threads").unwrap().as_arr().unwrap();
    assert_eq!(threads.len(), 1, "{r}");
    // its tid, and the system call it sleeps in
    let t = threads[0].as_str().unwrap();
    assert!(t.split(' ').next().unwrap().parse::<u32>().is_ok() && t.contains("syscall"), "{t}");
    let lines = || -> Vec<String> {
        let me = format!("check {id} (refuses.lean): its stop was refused ");
        lf_core::bugs::recent_log().into_iter().map(|(_, l)| l).filter(|l| l.contains(&me)).collect()
    };
    wait_for("the log line", || !lines().is_empty());
    std::thread::sleep(Duration::from_millis(1500));
    let logged = lines();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("outside Lean's code") && logged[0].contains("reference window") && logged[0].contains("its threads: "), "{}", logged[0]);
    // the thread ends: the check leaves status
    wait_for("the thread to end", || row().is_none());
    done.store(true, SeqCst);
    bump.join().unwrap();
    stop(server);
}
