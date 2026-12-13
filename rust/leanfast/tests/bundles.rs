//! The server's bug bundles for answers without a verdict (`leanfastd::bundles`): one per file per
//! server life, for every such answer but a cancel someone asked for; a thread given up on and the checks
//! in flight when the watchdog ended the server before are filed off the scheduler's thread.

mod common;

use common::*;
use leanfastd::ServerOptions;
use lf_core::config::MemoryAnswer;
use lf_core::json::Json;
use lf_core::proto::Request;
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn bundles(dir: &Path) -> Vec<(String, Json)> {
    let mut out: Vec<(String, Json)> = fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| {
                    let j = Json::parse(&fs::read_to_string(e.path().join("bug.json")).unwrap()).unwrap();
                    (e.file_name().to_string_lossy().into_owned(), j)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The `seen-*` notes in a bundle: later reasons for the same file.
fn seen(bundle: &Path) -> Vec<String> {
    fs::read_dir(bundle)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("seen-"))
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect()
}

/// The id in "leanfast: bug filed: ID (DIR...)", if the answer has one.
fn bug_id(stderr: &str) -> Option<String> {
    stderr.lines().find_map(|l| l.strip_prefix("leanfast: bug filed: ")).map(|r| r.split(' ').next().unwrap().to_string())
}

fn kind(j: &Json) -> &str {
    j.get("kind").and_then(Json::as_str).unwrap_or("")
}

fn reason(j: &Json) -> String {
    j.get("reason").and_then(Json::as_str).unwrap_or("").to_string()
}

#[test]
fn every_answer_without_a_verdict_files_one_bundle_per_file_but_a_cancel() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.shed_cooldown_ms = 0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));

    // Stopped for memory: 137 and a bundle with the bytes and the log lines of the decision.
    let big_text = "sleep 60000 mem=5000 own=5000\n";
    let big = s.file("big.lean", big_text);
    let out = s.run(&[&big]);
    assert_eq!(out.code, Some(137), "{out:?}");
    let id = bug_id(&out.stderr).unwrap_or_else(|| panic!("no bundle: {out:?}"));
    let b = bundles(&bugs);
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!((b[0].0.as_str(), b[0].1.get("exit_code").and_then(Json::as_i64)), (id.as_str(), Some(137)));
    assert!(reason(&b[0].1).starts_with("killed: over the memory limit"), "{:?}", b[0].1);
    assert_eq!(kind(&b[0].1), "memory-culprit");
    assert_eq!(fs::read_to_string(bugs.join(&id).join("big.lean")).unwrap(), big_text);
    let log = fs::read_to_string(bugs.join(&id).join("server.log")).unwrap();
    assert!(log.lines().any(|l| l.contains("big.lean") && l.contains("limit") && l.contains("stopped")), "{log}");
    // The same bytes again: the quarantine answers, with the same bundle and nothing written.
    let again = s.run(&[&big]);
    assert_eq!((again.code, bug_id(&again.stderr)), (Some(137), Some(id.clone())), "{again:?}");
    assert_eq!((bundles(&bugs).len(), seen(&bugs.join(&id)).len()), (1, 0));

    // Stopped for time.
    let slow = s.file("slow.lean", "sleep 60000\n-- slow\n");
    let out = s.run(&[&slow]);
    assert_eq!(out.code, Some(124), "{out:?}");
    let slow_id = bug_id(&out.stderr).unwrap_or_else(|| panic!("no bundle: {out:?}"));
    let b = bundles(&bugs);
    assert_eq!(b.iter().map(|(i, j)| (i == &slow_id, kind(j))).filter(|x| x.0).collect::<Vec<_>>(), [(true, "timeout")]);
    assert_eq!(bundles(&bugs).len(), 2);
    // Timed out again: no quarantine for time, so a fresh check, which times out again; its answer
    // names the same bundle, which notes it (a `seen-*` file) instead of a second one.
    let again = s.run(&[&slow]);
    assert!(again.stderr.starts_with("leanfast: killed: timeout after 1 s"), "{again:?}");
    assert_eq!((again.code, bug_id(&again.stderr)), (Some(124), Some(slow_id.clone())), "{again:?}");
    assert_eq!((bundles(&bugs).len(), seen(&bugs.join(&slow_id)).len()), (2, 1));

    // A cancel someone asked for is no bug.
    let c = s.file("c.lean", "sleep 60000\n-- c\n");
    let child = s.spawn(&[&c]);
    let running = || -> Vec<u64> {
        status(&server)
            .get("checks")
            .and_then(Json::as_arr)
            .map(|a| a.iter().filter(|c| c.get("file").and_then(Json::as_str) == Some("c.lean")).filter_map(|c| c.get("id")?.as_u64()).collect())
            .unwrap_or_default()
    };
    wait_for("c to run", || running().len() == 1);
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(running()[0])).unwrap();
    assert_eq!(Ran::from(child.wait_with_output().unwrap()), killed(130, "killed: cancelled"));
    assert_eq!(bundles(&bugs).len(), 2);
    stop(server);
}

#[test]
fn a_thread_that_does_not_stop_is_noted_in_its_files_bundle_once() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    let server = s.start(Arc::new(FakeEngine::default()));
    let deaf = s.file("deaf.lean", "hang 4000\n");
    let out = s.run(&[&deaf]);
    assert_eq!(out.code, Some(124), "{out:?}");
    let id = bug_id(&out.stderr).unwrap_or_else(|| panic!("no bundle: {out:?}"));
    // Given up after its grace: the bundle notes it, off the scheduler's thread; no second bundle.
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    wait_for("the note", || seen(&bugs.join(&id)).iter().any(|t| t.contains("its thread was given up")));
    // with the code its client got
    assert!(seen(&bugs.join(&id)).iter().any(|t| t.starts_with("124\n") && t.contains("(answered: timeout)")), "{:?}", seen(&bugs.join(&id)));
    // Asked again: no quarantine for time or for a thread that did not stop, so a fresh check, which
    // times out again; its answer names the same bundle, which notes it, and no second bundle.
    let notes = seen(&bugs.join(&id)).len();
    let again = s.run(&[&deaf]);
    assert!(again.stderr.starts_with("leanfast: killed: timeout after 1 s"), "{again:?}");
    assert_eq!((again.code, bug_id(&again.stderr)), (Some(124), Some(id.clone())), "{again:?}");
    assert!(seen(&bugs.join(&id)).len() > notes, "{:?}", seen(&bugs.join(&id)));
    assert_eq!(bundles(&bugs).len(), 1);

    // Cancelled on request, it ignores that too: the answer files nothing, the give-up a bundle of its
    // own ("its thread was given up"); the file is not refused afterwards.
    let deaf2 = s.file("deaf2.lean", "hang 4000\n-- 2\n");
    let child = s.spawn(&[&deaf2]);
    let running = || -> Vec<u64> {
        status(&server)
            .get("checks")
            .and_then(Json::as_arr)
            .map(|a| a.iter().filter(|c| c.get("file").and_then(Json::as_str) == Some("deaf2.lean")).filter_map(|c| c.get("id")?.as_u64()).collect())
            .unwrap_or_default()
    };
    wait_for("deaf2 to run", || running().len() == 1);
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(running()[0])).unwrap();
    let out = Ran::from(child.wait_with_output().unwrap());
    assert_eq!((out.code, bug_id(&out.stderr)), (Some(130), None), "{out:?}");
    wait_for("the second bundle", || bundles(&bugs).len() == 2);
    let b = bundles(&bugs);
    let (id2, j) = b.iter().find(|(i, _)| *i != id).unwrap();
    assert!(reason(j).contains("its thread was given up, a forced stop asked for (answered: cancelled)"), "{j:?}");
    // the code its client got
    assert_eq!((kind(j), j.get("exit_code").and_then(Json::as_i64)), ("given-up", Some(130)));
    // Asked again: a fresh check (no "did not stop when cancelled" from a quarantine), which times out;
    // its answer names the give-up's bundle, which notes it.
    let notes = seen(&bugs.join(id2)).len();
    let again = s.run(&[&deaf2]);
    assert!(again.stderr.starts_with("leanfast: killed: timeout after 1 s"), "{again:?}");
    assert_eq!((again.code, bug_id(&again.stderr).as_ref()), (Some(124), Some(id2)), "{again:?}");
    assert!(seen(&bugs.join(id2)).len() > notes);
    assert_eq!(bundles(&bugs).len(), 2);
    stop(server);
}

/// rc6 soak: a check whose client left (its harness gave up on it) and that ignores its cancellation
/// is given up as any other, but it is no defect of ours: no bundle, a counter in status.
#[test]
fn a_thread_given_up_after_its_client_left_files_no_bundle() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    s.cfg.cancel_grace_s = 0.2;
    let server = s.start(Arc::new(FakeEngine::default()));
    let deaf = s.file("deaf.lean", "hang 4000\n");
    let mut child = s.spawn(&[&deaf]);
    wait_for("it to run", || num(&status(&server), &["running"]) == 1);
    child.kill().unwrap();
    let _ = child.wait();
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    assert_eq!(num(&status(&server), &["memory", "client_left_given_up"]), 1);
    // the bundle would be filed off the scheduler's thread within 2 s
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(bundles(&bugs).len(), 0, "{:?}", bundles(&bugs));
    stop(server);
}

/// A check cancelled without memory urgency (a timeout here) gets `cancel_grace_no_memory_s` to see
/// its cancel, not the shorter `cancel_grace_s`: a cancel it sees frees its memory, a forced stop
/// keeps it until a restart.
#[test]
fn a_timed_out_check_gets_the_longer_grace_before_a_forced_stop() {
    let mut s = Scratch::new();
    s.cfg.timeout_s = 0.5;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.cancel_grace_no_memory_s = 2.0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let deaf = s.file("deaf.lean", "hang 6000\n");
    let t0 = std::time::Instant::now();
    assert_eq!(s.run(&[&deaf]).code, Some(124));
    std::thread::sleep(std::time::Duration::from_millis(1200).saturating_sub(t0.elapsed()));
    assert_eq!((engine.kills.load(std::sync::atomic::Ordering::SeqCst), num(&status(&server), &["lost_threads"])), (0, 0));
    wait_for("the forced stop", || engine.kills.load(std::sync::atomic::Ordering::SeqCst) == 1);
    assert!(t0.elapsed() >= std::time::Duration::from_millis(2400), "{:?}", t0.elapsed());
    stop(server);
}

#[test]
fn checks_in_flight_when_the_watchdog_ended_the_server_before_get_a_bundle_each() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    let kept_text = "sleep 10\n-- kept\n";
    let hash = lf_core::identity::Key::of_contents(kept_text.as_bytes());
    let other = lf_core::identity::Key::of_contents(b"other");
    let record = |json: String| {
        let mut b = json.into_bytes();
        b.resize(leanfastd::crashlog::RECORD - 1, b' ');
        b.push(b'\n');
        b
    };
    let entry = |id: u64, hash: &lf_core::identity::Key, file: &str| {
        record(format!(
            "{{\"id\":{id},\"hash\":\"{}\",\"file\":\"{file}\",\"start_ms\":1,\"solo\":false,\"solo_ended\":false,\"mem\":0,\"peak\":0,\"thread\":null,\"thread_peak\":0}}",
            hash.hex()
        ))
    };
    let mut journal =
        record("{\"pid\":999999,\"state\":\"left\",\"left\":\"watchdog: the canary did not answer\",\"watchdog\":true,\"footprint\":0,\"at_ms\":1}".into());
    journal.extend(entry(4, &hash, "kept.lean"));
    journal.extend(entry(5, &other, "other.lean"));
    fs::create_dir_all(&s.cfg.store).unwrap();
    fs::write(leanfastd::crashlog::journal_file(&s.cfg.store), journal).unwrap();
    let kept = leanfastd::crashlog::bytes_file(&s.cfg.store, &hash);
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    fs::write(&kept, kept_text).unwrap();

    let server = s.start(Arc::new(FakeEngine::default()));
    wait_for("two bundles", || bundles(&bugs).len() == 2);
    let b = bundles(&bugs);
    for (_, j) in &b {
        assert_eq!((kind(j), j.get("exit_code").and_then(Json::as_i64)), ("watchdog", Some(75)), "{j:?}");
        assert!(reason(j).starts_with("in flight when the server before (pid 999999) was ended by its watchdog"), "{j:?}");
    }
    let with_bytes: Vec<&String> = b.iter().filter(|(id, _)| bugs.join(id).join("kept.lean").exists()).map(|(id, _)| id).collect();
    assert_eq!(with_bytes.len(), 1, "{b:?}");
    assert_eq!(fs::read_to_string(bugs.join(with_bytes[0]).join("kept.lean")).unwrap(), kept_text);
    for (id, _) in &b {
        let account = fs::read_to_string(bugs.join(id).join("crash-journal.txt")).unwrap();
        assert!(account.contains("was ended by its watchdog"), "{account}");
    }
    stop(server);
}

/// Every file below `dir` (but `skip`) whose bytes contain `marker`.
fn holding(dir: &Path, skip: &Path, marker: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p == skip {
            continue;
        }
        if p.is_dir() {
            out.extend(holding(&p, skip, marker));
        } else if fs::read(&p).is_ok_and(|b| b.windows(marker.len()).any(|w| w == marker)) {
            out.push(p.display().to_string());
        }
    }
    out
}

#[test]
fn without_retention_no_file_bytes_are_left_on_disk() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    s.cfg.audit_fraction = 1.0;
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.no_retention = true;
    s.cfg.apply_no_retention();
    assert!(s.cfg.spool.is_none() && s.cfg.audit_fraction == 0.0);
    // what an earlier configuration of the store left (`leanfastd serve` deletes it; the library's
    // server is started directly here, so only what the server itself writes is tested)
    let marker = "SECRET_PROOF_TEXT_7f3a";
    // in flight when the server before was ended by its watchdog: a suspect, which runs alone, and a
    // solo run used to keep its bytes for a bug bundle (`crashlog::bytes_file`)
    let suspect_text = format!("-- {marker} suspect\n");
    let record = |json: String| {
        let mut b = json.into_bytes();
        b.resize(leanfastd::crashlog::RECORD - 1, b' ');
        b.push(b'\n');
        b
    };
    let mut journal =
        record("{\"pid\":999999,\"state\":\"left\",\"left\":\"watchdog: the canary did not answer\",\"watchdog\":true,\"footprint\":0,\"at_ms\":1}".into());
    journal.extend(record(format!(
        "{{\"id\":3,\"hash\":\"{}\",\"file\":\"suspect.lean\",\"start_ms\":1,\"solo\":false,\"solo_ended\":false,\"mem\":0,\"peak\":0,\"thread\":null,\"thread_peak\":0}}",
        lf_core::identity::Key::of_contents(suspect_text.as_bytes()).hex()
    )));
    fs::create_dir_all(&s.cfg.store).unwrap();
    fs::write(leanfastd::crashlog::journal_file(&s.cfg.store), journal).unwrap();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let suspect = s.file("suspect.lean", &suspect_text);
    assert_eq!(s.run(&[&suspect]).code, Some(0));
    assert_eq!(num(&status(&server), &["crash", "solo_runs"]), 1, "the suspect did not run alone");
    // accepted, rejected (sampled for the audit without no_retention), timed out (a bundle), cached
    let ok = s.file("ok.lean", &format!("-- {marker} ok\n"));
    let bad = s.file("bad.lean", &format!("exit 1\n-- {marker} bad\n"));
    let slow = s.file("slow.lean", &format!("sleep 60000\n-- {marker} slow\n"));
    assert_eq!(s.run(&[&ok]).code, Some(0));
    assert_eq!(s.run(&[&ok]).code, Some(0));
    assert_eq!(s.run(&[&bad]).code, Some(1));
    let out = s.run(&[&slow]);
    assert_eq!(out.code, Some(124), "{out:?}");
    let id = bug_id(&out.stderr).unwrap_or_else(|| panic!("no bundle: {out:?}"));
    let b = bundles(&bugs);
    // the suspect's (the journal's account, no bytes) and the timeout's
    assert_eq!(b.len(), 2, "{b:?}");
    let t = &b.iter().find(|(i, _)| *i == id).unwrap_or_else(|| panic!("{id} not in {b:?}")).1;
    assert_eq!(t.get("saved_as"), Some(&Json::Null));
    assert!(t.get("content_hash").and_then(Json::as_str).is_some_and(|h| h.len() == 64), "{t:?}");
    assert!(!bugs.join(&id).join("slow.lean").exists());
    stop(server);
    let left = holding(&s.dir, &s.work(), marker.as_bytes());
    assert!(left.is_empty(), "file bytes left on disk: {left:?}");
}
