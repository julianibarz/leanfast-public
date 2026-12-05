//! A suspect of a crash runs alone (`leanfastd::crashlog`); its thread given up on does not keep every
//! other check waiting. A binary of its own: a thread given up on is parked by its check id, which
//! the servers of other tests in the same process use too.

mod common;

use common::*;
use lf_core::identity::Key;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn verdict_of(name: &str, contents: &str, code: i32) -> Ran {
    Ran { stdout: FakeEngine::output(name, contents), stderr: String::new(), code: Some(code) }
}

/// The crash journal of a server that was ended (`watchdog`: by its watchdog) while these ran.
fn journal(s: &Scratch, pid: u32, watchdog: bool, running: &[(u64, &str, &str)]) {
    let record = |json: String| {
        let mut b = json.into_bytes();
        b.resize(leanfastd::crashlog::RECORD - 1, b' ');
        b.push(b'\n');
        b
    };
    let left = if watchdog { "\"left\":\"watchdog: the canary did not answer\",\"watchdog\":true" } else { "\"left\":null,\"watchdog\":false" };
    let mut j = record(format!("{{\"pid\":{pid},\"state\":\"left\",{left},\"footprint\":0,\"at_ms\":1}}"));
    for (id, file, text) in running {
        j.extend(record(format!(
            "{{\"id\":{id},\"hash\":\"{}\",\"file\":\"{file}\",\"start_ms\":1,\"solo\":false,\"solo_ended\":false,\"mem\":0,\"peak\":0,\"thread\":null,\"thread_peak\":0}}",
            Key::of_contents(text.as_bytes()).hex()
        )));
    }
    fs::create_dir_all(&s.cfg.store).unwrap();
    fs::write(leanfastd::crashlog::journal_file(&s.cfg.store), j).unwrap();
}

#[test]
fn a_suspect_of_two_crashes_whose_thread_is_given_up_does_not_hold_the_server() {
    let mut s = Scratch::new();
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    let deaf = "hang 60000\n-- deaf\n";
    // In flight at two ends of a server, the second beside a fresh suspect: it runs alone until it ends.
    journal(&s, 999_998, true, &[(1, "deaf.lean", deaf)]);
    stop(s.start(Arc::new(FakeEngine::default())));
    journal(&s, 999_999, true, &[(1, "deaf.lean", deaf), (2, "other.lean", "other\n")]);
    let server = s.start(Arc::new(FakeEngine::default()));
    let d = s.file("deaf.lean", deaf);
    let out = s.run(&[&d]);
    assert_eq!(out.code, Some(124), "{out:?}");
    wait_for("its thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    // What comes next runs.
    let x = s.file("x.lean", "x\n");
    let t0 = Instant::now();
    let mut c = s.patient_client(20_000);
    let out = Ran::from(c.arg(&x).output().unwrap());
    assert_eq!(out, verdict_of("x.lean", "x\n", 0));
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    stop(server);
}
