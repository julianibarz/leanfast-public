//! What follows a server's end for a client that waits: it gets an answer, never silence until its
//! deadline (the process-level test is `tests/test_server_end.py`).

mod common;

use common::*;
use std::thread;
use std::sync::Arc;
use std::time::Duration;

fn verdict_of(name: &str, contents: &str, code: i32) -> Ran {
    Ran { stdout: FakeEngine::output(name, contents), stderr: String::new(), code: Some(code) }
}

#[test]
fn a_client_of_the_file_transport_waits_anew_after_its_server_had_its_request() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    let server = s.start(Arc::new(FakeEngine::default()));
    let spool = s.cfg.spool.clone().unwrap();
    let a = s.file("a.lean", "sleep 3000\n-- a\n");
    // A wait shorter than the check: it is the time without a server that has the request.
    let mut c = s.patient_client(1500);
    c.env("LEANFAST_DEBUG", "1").env("LEANFAST_TRANSPORT", "spool").env("LEANFAST_SPOOL", &spool).env_remove("LEANFAST_SOCKET").arg(&a);
    let running = c.spawn().unwrap();
    wait_for("a to run", || num(&status(&server), &["running"]) == 1);
    thread::sleep(Duration::from_millis(2000));
    stop(server);
    let next = s.start(Arc::new(FakeEngine::default()));
    let t0 = std::time::Instant::now();
    let out = Ran::from(running.wait_with_output().unwrap());
    let want = verdict_of("a.lean", "sleep 3000\n-- a\n", 0);
    assert_eq!((&out.stdout, out.code), (&want.stdout, want.code), "{out:?}");
    // sent again at once: the next server's process id is this one's, its start is not
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?} {out:?}", t0.elapsed());
    stop(next);
}
