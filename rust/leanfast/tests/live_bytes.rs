//! Per-check figures from the allocator's exact count (lr-alloc's `lr_alloc_live_bytes`, through
//! `leanfastd::LiveBytes`), and the scaled touched pages without it. The provider here is a fake: a
//! table by check id that the test fills, and a list of the tags it was asked to release.

mod common;

use common::*;
use leanfastd::{LiveBytes, ServerOptions};
use lf_core::config::MemoryAnswer;
use lf_core::json::Json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MB: u64 = 1 << 20;

#[derive(Default)]
struct FakeAlloc {
    live: Mutex<HashMap<u64, u64>>,
    released: Mutex<Vec<u64>>,
}

impl FakeAlloc {
    fn provider(self: &Arc<Self>) -> LiveBytes {
        let (a, b) = (self.clone(), self.clone());
        LiveBytes {
            read: Arc::new(move |tag| a.live.lock().unwrap().get(&tag).copied().unwrap_or(0)),
            release: Arc::new(move |tag| {
                b.live.lock().unwrap().remove(&tag);
                b.released.lock().unwrap().push(tag);
            }),
        }
    }
    fn set(&self, tag: u64, bytes: u64) {
        self.live.lock().unwrap().insert(tag, bytes);
    }
    fn released(&self) -> Vec<u64> {
        self.released.lock().unwrap().clone()
    }
}

fn running_ids(server: &leanfastd::Server) -> Vec<u64> {
    let st = status(server);
    st.get("checks")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .filter(|c| c.get("state").unwrap().as_str() == Some("running"))
        .map(|c| c.get("id").unwrap().as_u64().unwrap())
        .collect()
}

fn source(server: &leanfastd::Server) -> String {
    status(server).get("memory").unwrap().get("per_check_source").unwrap().as_str().unwrap().to_string()
}

fn wait_out(child: std::process::Child) -> Ran {
    Ran::from(child.wait_with_output().unwrap())
}

/// With the allocator's count, a check is stopped for what it holds by that count: 30 GB touched at
/// 200 MB live runs to its end; 1.5 GB live over the 1 GB limit is stopped whatever its threads touched.
/// Each check's count is released once it has ended.
#[test]
fn with_the_allocators_count_a_check_is_stopped_for_its_live_bytes_and_its_tag_is_released_at_its_end() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let opts = ServerOptions { live_bytes: Some(alloc.provider()), ..counting_threads(&engine, ServerOptions::default()) };
    let server = s.start_with(engine.clone(), opts);
    assert_eq!(source(&server), "lr_alloc");

    let churn = format!("sleep 800 own={}\n-- churn\n", 30_000 * MB);
    let child = s.spawn(&[&s.file("churn.lean", &churn)]);
    wait_for("churn to run", || running_ids(&server).len() == 1);
    let churn_id = running_ids(&server)[0];
    alloc.set(churn_id, 200 * MB);
    let out = wait_out(child);
    assert_eq!(out.code, Some(0), "{out:?}");
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 0);
    alloc.set(churn_id, 0);
    wait_for("churn's tag to be released", || alloc.released().contains(&churn_id));

    let held = format!("sleep 60000 own={}\n-- held\n", 10 * MB);
    let child = s.spawn(&[&s.file("held.lean", &held)]);
    wait_for("held to run", || running_ids(&server).len() == 1);
    let held_id = running_ids(&server)[0];
    alloc.set(held_id, 1500 * MB);
    let out = wait_out(child);
    assert_eq!(out.code, Some(137), "{out:?}");
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 1);
    // a cut check's tag stays counted while it holds memory (on its way back), then goes
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!alloc.released().contains(&held_id));
    assert!(num(&status(&server), &["memory", "ending_bytes"]) >= 1500 * MB, "{}", status(&server));
    alloc.set(held_id, 0);
    wait_for("held's tag to be released", || alloc.released().contains(&held_id));
    // each once
    let r = alloc.released();
    assert_eq!((r.iter().filter(|t| **t == churn_id).count(), r.iter().filter(|t| **t == held_id).count()), (1, 1));
    stop(server);
}

/// A check given up on still has a thread working for it: its count stays (it is the given-up
/// thread's figure) until that thread has ended.
#[test]
fn a_given_up_checks_tag_is_released_only_when_its_thread_has_ended() {
    let mut s = Scratch::new();
    s.cfg.memory_poll_ms = 20;
    s.cfg.timeout_s = 0.5;
    s.cfg.cancel_grace_s = 0.2;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let opts = ServerOptions { live_bytes: Some(alloc.provider()), ..counting_threads(&engine, ServerOptions::default()) };
    let server = s.start_with(engine.clone(), opts);
    let child = s.spawn(&[&s.file("deaf.lean", "hang 2500\n")]);
    wait_for("deaf to run", || running_ids(&server).len() == 1);
    let id = running_ids(&server)[0];
    alloc.set(id, 300 * MB);
    assert_eq!(wait_out(child).code, Some(124));
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    // several polls while it is given up: not released, and its figure is the allocator's
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!alloc.released().contains(&id));
    let st = status(&server);
    let rows = st.get("checks").unwrap().as_arr().unwrap();
    let lost: Vec<_> = rows.iter().filter(|c| c.get("state").and_then(Json::as_str) == Some("lost")).collect();
    assert_eq!(lost.len(), 1, "{st}");
    assert_eq!(lost[0].get("thread_bytes").and_then(Json::as_u64), Some(300 * MB), "{st}");
    wait_for("the thread to end", || num(&status(&server), &["lost_threads"]) == 0);
    alloc.set(id, 0);
    wait_for("its tag to be released", || alloc.released().contains(&id));
    stop(server);
}

/// Without the allocator's count (stock mimalloc), the figures are touched pages scaled by real growth.
#[test]
fn without_the_allocators_count_figures_are_touched_pages_scaled() {
    // this test binary links no runtime: the default finds no lr-alloc
    assert!(ServerOptions::default().live_bytes.is_none());
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    assert_eq!(source(&server), "touched_scaled");
    // its own threads touched 1.5 GB and the footprint grew by it: stopped
    let held = format!("sleep 60000 own={}\n-- held\n", 1500 * MB);
    let out = wait_out(s.spawn(&[&s.file("held.lean", &held)]));
    assert_eq!(out.code, Some(137), "{out:?}");
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 1);
    stop(server);
}

/// Soak rc9b, lf-bench-9: given-up checks "held" 66.8 GB of a footprint of 37.4 GB, and decisions (the
/// drain for memory held by given-up checks) rested on it. That figure was the most their threads
/// touched, which counts again every page given back and faulted in anew, and never fell with a
/// reclaim. With the allocator's count it is the check's live bytes now (down when its memory is
/// reclaimed); either way the sum is never more than the footprint grew over the idle base.
#[test]
fn what_given_up_checks_hold_is_their_live_count_and_never_more_than_the_footprint_grew() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    for with_live in [true, false] {
        let mut s = Scratch::new();
        s.cfg.memory_poll_ms = 20;
        s.cfg.cancel_grace_s = 0.2;
        // stopped over its own limit: by the allocator's count, or by what its threads touched
        s.cfg.memory_answer = MemoryAnswer::Killed;
        s.cfg.memory_check_bytes = 1000 * MB;
        s.cfg.memory_check_auto = false;
        let engine = Arc::new(FakeEngine::default());
        let alloc = Arc::new(FakeAlloc::default());
        let fp = Arc::new(AtomicU64::new(500 * MB));
        let f = fp.clone();
        let opts = ServerOptions {
            footprint: Arc::new(move || Some(f.load(SeqCst))),
            live_bytes: with_live.then(|| alloc.provider()),
            ..counting_threads(&engine, ServerOptions::default())
        };
        let server = s.start_with(engine.clone(), opts);
        wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
        // a check that keeps the server busy (with nothing running, what given-up checks hold goes
        // into the idle base)
        let busy = s.spawn(&[&s.file("busy.lean", "sleep 3000\n")]);
        wait_for("busy to run", || running_ids(&server).len() == 1);
        let busy_id = running_ids(&server)[0];
        // its threads touched 40 GB; it holds 2 GB by the allocator's count; the process grew by 2.5 GB
        let child = s.spawn(&[&s.file("deaf.lean", &format!("hang 3000 own={}\n", 40_000 * MB))]);
        wait_for("deaf to run", || running_ids(&server).len() == 2);
        let id = running_ids(&server).into_iter().find(|i| *i != busy_id).unwrap();
        alloc.set(id, 2000 * MB);
        fp.store(3000 * MB, SeqCst);
        assert_eq!(wait_out(child).code, Some(137));
        wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let held = || num(&status(&server), &["memory", "given_up_held_bytes"]);
        if with_live {
            assert_eq!(held(), 2000 * MB, "{}", status(&server));
            // its memory reclaimed: what it holds falls with it
            alloc.set(id, 100 * MB);
            wait_for("the held figure to fall", || held() == 100 * MB);
        } else {
            assert_eq!(held(), 2500 * MB, "{}", status(&server));
        }
        assert_eq!(wait_out(busy).code, Some(0));
        wait_for("the thread to end", || num(&status(&server), &["lost_threads"]) == 0);
        stop(server);
    }
}

/// rc9j, lf-bench-2: given_up_held_bytes climbed 5.1 -> 12.85 GB with no check given up, following a
/// running check's growth: a given-up check whose thread had ended stayed counted as what it held at its
/// end less what the footprint had fallen by since, so its "held" came back as the footprint grew; the
/// drain for held memory then cut 5 running checks. With the allocator's count, what given-up checks
/// hold is the live count of the tags of checks given up now: 0 once their threads have ended, however
/// the footprint moves after.
#[test]
fn given_up_memory_is_the_live_count_of_checks_given_up_now_not_the_footprints_growth() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let mut s = Scratch::new();
    s.cfg.memory_poll_ms = 20;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let fp = Arc::new(AtomicU64::new(500 * MB));
    let f = fp.clone();
    let opts = ServerOptions {
        footprint: Arc::new(move || Some(f.load(SeqCst))),
        live_bytes: Some(alloc.provider()),
        ..counting_threads(&engine, ServerOptions::default())
    };
    let server = s.start_with(engine.clone(), opts);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    // busy runs throughout (with nothing running, an idle poll folds what is left into the idle base)
    let busy = s.spawn(&[&s.file("busy.lean", "sleep 8000\n")]);
    wait_for("busy to run", || running_ids(&server).len() == 1);
    let busy_id = running_ids(&server)[0];
    // deaf holds 2 GB, is stopped over its limit, ignores its cancel, and is given up
    let child = s.spawn(&[&s.file("deaf.lean", "hang 1000\n")]);
    wait_for("deaf to run", || running_ids(&server).len() == 2);
    let id = running_ids(&server).into_iter().find(|i| *i != busy_id).unwrap();
    alloc.set(id, 2000 * MB);
    fp.store(2500 * MB, SeqCst);
    assert_eq!(wait_out(child).code, Some(137));
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    let held = || num(&status(&server), &["memory", "given_up_held_bytes"]);
    wait_for("its live count to be held", || held() == 2000 * MB);
    // its thread ends with its tag still live; then its tag is reclaimed and the footprint falls
    wait_for("the thread to end", || num(&status(&server), &["lost_threads"]) == 0);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(held(), 0, "{}", status(&server));
    assert_eq!(running_ids(&server), [busy_id]);
    alloc.set(id, 0);
    fp.store(500 * MB, SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(100));
    // the footprint grows by 3 GB (busy, under its own limit, and what no check accounts for): none of
    // it is given-up memory
    alloc.set(busy_id, 900 * MB);
    for _ in 0..10 {
        fp.fetch_add(300 * MB, SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert_eq!(held(), 0, "{}", status(&server));
    }
    assert_eq!(running_ids(&server), [busy_id]);
    alloc.set(busy_id, 0);
    assert_eq!(wait_out(busy).code, Some(0));
    stop(server);
}

/// rc9e, lf-bench-9: 5b35e alone was stopped at the shared lane's 24 GB per-check limit with a "peak"
/// of 24.7 GB, where stock Lean's whole process peaks at 15.8 GB; we take 35 times its minor faults
/// (pages freed and touched again). With the allocator's count every per-check figure is live bytes:
/// a check that churns (allocates and frees again and again) far over its lane's limit in touched
/// pages, and stays under it in live bytes, is not stopped (neither by its own limit nor by the
/// process's limits), and its answer's own peak is its live peak.
#[test]
fn a_check_that_churns_over_its_limit_in_touched_pages_but_not_in_live_bytes_is_not_stopped() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let mut s = Scratch::new();
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_solo_bytes = 1500 * MB;
    s.cfg.memory_soft_bytes = 2000 * MB;
    s.cfg.memory_hard_bytes = 2500 * MB;
    s.cfg.memory_abort_bytes = 3000 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    // the process holds what the checks hold live
    let a = alloc.clone();
    let opts = ServerOptions {
        live_bytes: Some(alloc.provider()),
        ..counting_threads(&engine, ServerOptions::default())
    };
    let opts = ServerOptions { footprint: Arc::new(move || Some(100 * MB + a.live.lock().unwrap().values().sum::<u64>())), ..opts };
    let server = s.start_with(engine.clone(), opts);
    // its threads touch 20 GB/s: 60 GB in its 3 s, 60 times its limit
    let churn = format!("sleep 3000 own=0 owngrow={}\n-- churn\n", 20_000 * MB / 1000);
    let child = s.spawn(&[&s.file("churn.lean", &churn)]);
    wait_for("churn to run", || running_ids(&server).len() == 1);
    let id = running_ids(&server)[0];
    // live: up to 800 MB and back to 200 MB, again and again
    let done = Arc::new(AtomicBool::new(false));
    let (d, al) = (done.clone(), alloc.clone());
    let churner = std::thread::spawn(move || {
        let mut up = false;
        while !d.load(SeqCst) {
            up = !up;
            al.set(id, if up { 800 * MB } else { 200 * MB });
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    });
    let out = wait_out(child);
    done.store(true, SeqCst);
    churner.join().unwrap();
    assert_eq!(out.code, Some(0), "{out:?}");
    let st = status(&server);
    let n = |k: &str| num(&st, &["memory", k]);
    assert_eq!((n("check_limit_cancels"), n("sheds"), n("early_stops"), n("retries")), (0, 0, 0, 0), "{st}");
    stop(server);
    let v = s.verdicts_on_disk();
    assert_eq!(v.len(), 1, "{v:?}");
    let peak = v[0].get("mem_own_peak_mb").and_then(Json::as_f64).unwrap();
    assert!((200.0..=800.0).contains(&peak), "{}", v[0]);
}

const GB: u64 = 1 << 30;

/// What `leanfast FILE` printed when the engine answered with exit code 0.
fn answered(name: &str, contents: &str) -> Ran {
    Ran { stdout: FakeEngine::output(name, contents), stderr: String::new(), code: Some(0) }
}

/// A server whose footprint is a base the test sets (memory no check holds: given-up checks, the
/// engine's own) plus what the checks hold by the fake allocator's count.
fn with_live_footprint(s: &Scratch, engine: &Arc<FakeEngine>, alloc: &Arc<FakeAlloc>, base: u64) -> (leanfastd::Server, Arc<std::sync::atomic::AtomicU64>) {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let base = Arc::new(AtomicU64::new(base));
    let (b, a) = (base.clone(), alloc.clone());
    let opts = ServerOptions {
        live_bytes: Some(alloc.provider()),
        footprint: Arc::new(move || Some(b.load(SeqCst) + a.live.lock().unwrap().values().sum::<u64>())),
        ..counting_threads(engine, ServerOptions::default())
    };
    (s.start_with(engine.clone(), opts), base)
}

/// The limits of the 64 GB VMs (soft 40, hard 48, abort 56 GB), the shared lane's limit per check as
/// "auto" makes it there (`Config::check_limit` with a 2 GB image: 36 GB).
fn vm_limits(s: &mut Scratch) {
    s.cfg.concurrency = 4;
    s.cfg.memory_soft_bytes = 40 * GB;
    s.cfg.memory_hard_bytes = 48 * GB;
    s.cfg.memory_abort_bytes = 56 * GB;
    s.cfg.memory_check_auto = true;
    s.cfg.memory_check_bytes = s.cfg.check_limit(64 * GB, 2 * GB);
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.cancel_grace_s = 10.0;
}

/// Starts `files` one after the other; their check ids in that order.
fn start_each(s: &Scratch, server: &leanfastd::Server, files: &[String]) -> (Vec<std::process::Child>, Vec<u64>) {
    let (mut children, mut ids) = (Vec::new(), Vec::new());
    for f in files {
        children.push(s.patient_client(60_000).arg(f).spawn().unwrap());
        wait_for("the check to run", || running_ids(server).len() == ids.len() + 1);
        ids.push(running_ids(server).into_iter().find(|i| !ids.contains(i)).unwrap());
    }
    (children, ids)
}

/// rc9i, lf-bench-3b: fa81dd9dc4ca_cached_cases (stock: 1393 s, some 33 GB) was stopped on a projection
/// at 7.9 GB ("grows by 310 MB/s ... within 5.0 s") while other checks held most of a 47.7 GB
/// footprint, stopped again as a victim, then at the shared lane's 24 GB limit, and timed out. Stops
/// are made only at the hard and abort limits, and the shared lane's limit is above what such a file
/// needs: a check that rises fast to 33 GB beside two others (6 MB and 2 GB) and 8 GB nobody holds,
/// over the soft limit and under the hard one, is never stopped, and all three answer in one attempt.
#[test]
fn a_heavy_check_of_33_gb_beside_two_others_answers_in_one_attempt() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let mut s = Scratch::new();
    vm_limits(&mut s);
    assert!(s.cfg.memory_check_bytes > 36 * GB);
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, _base) = with_live_footprint(&s, &engine, &alloc, 9 * GB);
    // the engine's figure for tiny is the process's growth since it began (30 GB), as the embedded
    // engine's is: it is charged no more than its own 6 MB
    let texts = ["sleep 8000\n-- heavy\n", "sleep 8000 mem=32212254720\n-- tiny\n", "sleep 8000\n-- mid\n"];
    let files: Vec<String> = ["heavy.lean", "tiny.lean", "mid.lean"].iter().zip(texts).map(|(n, t)| s.file(n, t)).collect();
    let (children, ids) = start_each(&s, &server, &files);
    alloc.set(ids[1], 6 * MB);
    alloc.set(ids[2], 2 * GB);
    // heavy: 0.5 -> 25 GB in 2 s (12 GB/s), on to 33 GB by 2 GB/s (stopped short of its own limit
    // only by what it grows by in the time to stop growing: `own_lead`), held
    let done = Arc::new(AtomicBool::new(false));
    let (d, al, heavy) = (done.clone(), alloc.clone(), ids[0]);
    let ramp = std::thread::spawn(move || {
        let t0 = Instant::now();
        while !d.load(SeqCst) {
            let t = t0.elapsed().as_secs_f64();
            let gb = if t < 2.0 { 0.5 + 12.25 * t } else { (25.0 + 2.0 * (t - 2.0)).min(33.0) };
            al.set(heavy, (gb * GB as f64) as u64);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    wait_for("the footprint over the soft limit", || num(&status(&server), &["memory", "footprint_bytes"]) > 40 * GB);
    let st = status(&server);
    let tiny = st.get("checks").unwrap().as_arr().unwrap().iter().find(|c| c.get("id").and_then(Json::as_u64) == Some(ids[1])).unwrap().clone();
    assert_eq!((num(&tiny, &["mem_bytes"]), num(&tiny, &["process_growth_bytes"])), (6 * MB, 30 * GB), "{tiny}");
    assert!(num(&st, &["memory", "unattributed_bytes"]) >= 8 * GB, "{st}");
    let outs: Vec<Ran> = children.into_iter().map(wait_out).collect();
    done.store(true, SeqCst);
    ramp.join().unwrap();
    for ((o, f), t) in outs.iter().zip(&files).zip(texts) {
        assert_eq!(*o, answered(std::path::Path::new(f).file_name().unwrap().to_str().unwrap(), t));
    }
    let st = status(&server);
    let n = |k: &str| num(&st, &["memory", k]);
    assert_eq!((n("sheds"), n("early_stops"), n("retries"), n("check_limit_cancels")), (0, 0, 0, 0), "{st}");
    assert_eq!(s.left.load(SeqCst), 0);
    stop(server);
    let v = s.verdicts_on_disk();
    let tiny = v.iter().find(|x| x.get("file").and_then(Json::as_str).is_some_and(|f| f.ends_with("tiny.lean"))).unwrap();
    assert!(tiny.get("mem_peak_mb").and_then(Json::as_f64).unwrap() <= 6.0, "{tiny}");
}

/// rc9i, lf-bench-9: checks of native_decide files held 5-6 MB by the allocator's count (exact: their
/// interpreter and kernel work is tagged), while the footprint was memory of a solo-lane check and of
/// given-up ones; at the abort horizon and the hard limit they were stopped one after another "at 0.0
/// GB (its own threads)", requeued, and the file timed out. Over the hard limit and growing with no
/// running check that holds a share worth stopping, nothing is cut: the engine is asked to let go of
/// memory, the decision says why, and the checks answer in one attempt. With a check that holds a
/// share running beside a smaller one that grows, the largest goes, not the grower.
#[test]
fn over_the_hard_limit_a_check_that_holds_nothing_is_never_the_victim_and_the_largest_goes() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut s = Scratch::new();
    vm_limits(&mut s);
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, base) = with_live_footprint(&s, &engine, &alloc, 2 * GB);
    let texts = ["sleep 4000\n-- zero a\n", "sleep 4000\n-- zero b\n"];
    let files: Vec<String> = ["za.lean", "zb.lean"].iter().zip(texts).map(|(n, t)| s.file(n, t)).collect();
    let (children, ids) = start_each(&s, &server, &files);
    for id in &ids {
        alloc.set(*id, 6 * MB);
    }
    // memory nobody holds grows past the hard limit, toward the abort limit
    let releases = engine.releases.load(SeqCst);
    for gb in 30..=54 {
        base.store(gb * GB, SeqCst);
        std::thread::sleep(Duration::from_millis(40));
    }
    wait_for("a decision with no victim", || num(&status(&server), &["memory", "no_victim"]) > 0);
    assert!(engine.releases.load(SeqCst) > releases);
    let d = status(&server).get("memory").unwrap().get("last_decision").cloned().unwrap();
    assert!(d.get("choice").and_then(Json::as_str).unwrap_or("").contains("no check that may be stopped holds"), "{d}");
    assert_eq!(num(&status(&server), &["memory", "sheds"]), 0);
    base.store(2 * GB, SeqCst);
    for (o, (f, t)) in children.into_iter().map(wait_out).zip(["za.lean", "zb.lean"].iter().zip(texts)) {
        assert_eq!(o, answered(f, t));
    }
    assert_eq!(num(&status(&server), &["memory", "retries"]), 0);

    // a grower of 3 GB (the oldest), a still check of 12 GB and a tiny one, the newest: over the hard
    // limit, the most recently started check over its reservation (1 GB by default) that holds a
    // share worth stopping goes: the 12 GB one (the tiny one gives nothing back)
    let texts = ["sleep 8000\n-- grower\n", "sleep 8000\n-- still\n", "sleep 4000\n-- tiny\n"];
    let files: Vec<String> = ["grower.lean", "still.lean", "tiny.lean"].iter().zip(texts).map(|(n, t)| s.file(n, t)).collect();
    let (children, ids) = start_each(&s, &server, &files);
    alloc.set(ids[1], 12 * GB);
    alloc.set(ids[2], 6 * MB);
    let mut gb = 3.0;
    while num(&status(&server), &["memory", "sheds"]) == 0 {
        gb += 0.05;
        alloc.set(ids[0], (gb * GB as f64) as u64);
        base.store(if gb > 3.5 { 36 * GB } else { 2 * GB }, SeqCst);
        std::thread::sleep(Duration::from_millis(10));
        assert!(gb < 40.0, "{}", status(&server));
    }
    let d = status(&server).get("memory").unwrap().get("last_decision").cloned().unwrap();
    assert_eq!(d.get("victim").and_then(Json::as_u64), Some(ids[1]), "{d}");
    base.store(2 * GB, SeqCst);
    alloc.set(ids[0], GB);
    alloc.set(ids[1], 0);
    // the tiny one and the grower answer in their attempt, the still one in its next
    for (o, (f, t)) in children.into_iter().map(wait_out).zip(["grower.lean", "still.lean", "tiny.lean"].iter().zip(texts)) {
        assert_eq!(o, answered(f, t));
    }
    assert_eq!(num(&status(&server), &["memory", "retries"]), 1);
    stop(server);
}

/// rc9i, lf-bench-9 (10:21:26): 1.0 s after a 51 GB check was given up, while its reclaim was freeing
/// it, the server left "over the soft limit with no check running" with five requests waiting. An
/// exit with no check running first asks the engine to let go of memory and waits for it
/// (`IDLE_RELEASE_WAIT`, and the reclaims of given-up checks): memory that comes back meanwhile keeps
/// the server, and the waiting request runs in it. When nothing comes back, it leaves, an idle exit
/// counted with requests waiting (it cuts no running check; they run in the next server).
#[test]
fn over_the_limit_with_no_check_running_the_server_waits_for_memory_to_come_back_before_it_leaves() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut s = Scratch::new();
    vm_limits(&mut s);
    s.cfg.concurrency = 1;
    s.cfg.memory_idle_exit_s = 0.2;
    s.cfg.memory_idle_restart_bytes = 0;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, base) = with_live_footprint(&s, &engine, &alloc, 2 * GB);
    // a check runs (it holds nothing: not stopped) while the footprint goes over the hard limit and
    // a request queues behind it; then nothing runs, and requests wait (they do not run over the hard
    // limit)
    let phase = |a: &str, b: &str| {
        let fa = s.file(a, "sleep 600\n");
        let running = s.spawn(&[&fa]);
        wait_for("a check to run", || running_ids(&server).len() == 1);
        base.store(50 * GB, SeqCst);
        wait_for("admission held", || status(&server).get("admission").and_then(Json::as_str) == Some("memory"));
        let fb = s.file(b, "x\n");
        let waiting = s.patient_client(60_000).arg(&fb).spawn().unwrap();
        wait_for("the request to queue", || num(&status(&server), &["queued"]) == 1);
        let releases = engine.releases.load(SeqCst);
        assert_eq!(wait_out(running), answered(a, "sleep 600\n"));
        (Instant::now(), releases, waiting)
    };
    let (idle, releases, waiting) = phase("a.lean", "b.lean");
    wait_for("the engine asked to let go", || engine.releases.load(SeqCst) > releases);
    // the memory comes back within the wait: no exit, the request runs here
    std::thread::sleep(Duration::from_millis(1200).saturating_sub(idle.elapsed()));
    assert_eq!(s.left.load(SeqCst), 0);
    base.store(2 * GB, SeqCst);
    assert_eq!(wait_out(waiting), answered("b.lean", "x\n"));
    assert_eq!(s.left.load(SeqCst), 0);
    // it does not come back: the server leaves, after the wait
    let (idle, _, mut waiting) = phase("c.lean", "d.lean");
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert!(idle.elapsed() >= Duration::from_secs(2), "{:?}", idle.elapsed());
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    drop(waiting.kill());
}

/// rc9j, lf-bench-9: the solo lane's limit (57.3 GB) was over the 48 GiB hard limit; the solo check
/// grew to 38-52 GB beside shared checks, nothing could be stopped until the abort limit, and the
/// footprint overshot it to 59.4 GB on a 62 GB VM. The solo limit is now at most the hard limit less
/// what the shared lane holds and the idle footprint, and over the hard limit the solo check is the
/// culprit when it holds the most: a solo check that grows without end beside a shared check is
/// stopped with the footprint within a poll's growth of the hard limit; the shared check answers.
#[test]
fn a_solo_check_that_grows_beside_shared_checks_keeps_the_footprint_under_the_hard_limit() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_check_bytes = 1500 * MB;
    s.cfg.memory_check_auto = false;
    // as rc9j: the configured solo limit is over the hard limit
    s.cfg.memory_solo_bytes = 40 * GB;
    s.cfg.memory_solo_auto = false;
    s.cfg.memory_soft_bytes = 4 * GB;
    s.cfg.memory_hard_bytes = 5 * GB;
    s.cfg.memory_abort_bytes = 6 * GB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.cancel_grace_s = 10.0;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, _base) = with_live_footprint(&s, &engine, &alloc, GB);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == GB);
    let side_text = "sleep 6000\n-- side\n";
    let (mut children, ids) = start_each(&s, &server, &[s.file("side.lean", side_text)]);
    alloc.set(ids[0], GB);
    // big goes over the shared lane's limit: requeued to the solo lane, where it runs
    let big = s.file("big.lean", "sleep 60000\n-- big\n");
    children.push(s.patient_client(60_000).arg(&big).spawn().unwrap());
    wait_for("big to run", || running_ids(&server).len() == 2);
    let first = running_ids(&server).into_iter().find(|i| *i != ids[0]).unwrap();
    alloc.set(first, 2 * GB);
    let solo = || status(&server).get("memory").unwrap().get("lanes").unwrap().get("solo_running").and_then(Json::as_u64);
    wait_for("big in the solo lane", || solo().is_some());
    let big_id = solo().unwrap();
    alloc.set(first, 0);
    let lanes = status(&server).get("memory").unwrap().get("lanes").cloned().unwrap();
    // at most the hard limit less the idle footprint and what the shared lane holds
    assert!(num(&lanes, &["solo_limit_bytes"]) <= 4 * GB, "{lanes}");
    // the solo check grows by 1 GB/s, without end, until it is stopped
    let (done, most) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (d, m, al) = (done.clone(), most.clone(), alloc.clone());
    let grow = std::thread::spawn(move || {
        let t0 = Instant::now();
        while !d.load(SeqCst) {
            al.set(big_id, (t0.elapsed().as_secs_f64() * GB as f64) as u64);
            m.fetch_max(GB + al.live.lock().unwrap().values().sum::<u64>(), SeqCst);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let big_out = wait_out(children.pop().unwrap());
    done.store(true, SeqCst);
    grow.join().unwrap();
    assert_eq!(big_out.code, Some(137), "{big_out:?}");
    let most = most.load(SeqCst);
    // its stop is seen at the next poll, the release of its memory the poll after
    assert!(most <= 5 * GB + 256 * MB, "the footprint reached {} MB", most >> 20);
    alloc.set(big_id, 0);
    assert_eq!(wait_out(children.pop().unwrap()), answered("side.lean", side_text));
    let st = status(&server);
    assert_eq!(s.left.load(SeqCst), 0);
    // stopped as the culprit of the solo lane, at its limit (the hard limit less the rest)
    let q = st.get("quarantine").unwrap().get("files").unwrap().as_arr().unwrap();
    assert!(q.iter().any(|f| f.get("file").and_then(Json::as_str) == Some("big.lean")), "{st}");
    stop(server);
}

/// Every memory limit comes from the machine's memory (rc9k): soft, hard and abort are 0.60, 0.70 and
/// 0.80 of it, the file's values only where lower, abort + margin at most its memory less max(3 GB,
/// 5%) (rc9j, lf-bench-3b: absolute 48/56 GiB on a 63.2 GB VM, the kernel killed the server at 58.3
/// GB). (The start-up log line is `Config::clamp_to_machine`'s, tested there.)
#[test]
fn the_memory_limits_come_from_the_machines_memory() {
    for (ram, file) in [(63_200 * MB, (40, 48, 56)), (62 * GB, (40, 48, 56)), (128 * GB, (40, 48, 56)), (64 * GB, (20, 30, 0))] {
        let mut s = Scratch::new();
        s.cfg.memory_soft_bytes = file.0 * GB;
        s.cfg.memory_hard_bytes = file.1 * GB;
        s.cfg.memory_abort_bytes = file.2 * GB;
        let opts = ServerOptions { machine_memory: ram, ..ServerOptions::default() };
        // Scratch::start_with leaves the limits as set: start the server directly
        let server = leanfastd::Server::start_with(s.cfg.clone(), Arc::new(FakeEngine::default()), opts).unwrap();
        let st = status(&server);
        let m = st.get("memory").unwrap();
        let of = |f: f64| (ram as f64 * f) as u64;
        let lower = |file: u64, f: f64| if file == 0 { of(f) } else { (file * GB).min(of(f)) };
        assert_eq!(num(m, &["soft_bytes"]), lower(file.0, 0.60), "{m}");
        assert_eq!(num(m, &["hard_bytes"]), lower(file.1, 0.70), "{m}");
        assert_eq!(num(m, &["abort_bytes"]), lower(file.2, 0.80), "{m}");
        let (abort, margin) = (num(m, &["abort_bytes"]), num(m, &["abort_margin_bytes"]));
        assert!(abort + margin <= ram - (3 * GB).max(ram / 20), "abort {} MB + margin {} MB on {} MB", abort >> 20, margin >> 20, ram >> 20);
        assert!(margin >= GB, "{m}");
        if ram < 64 * GB {
            // where the kernel killed the server on lf-bench-3b
            assert!(abort + margin < 58_300 * MB, "{m}");
        }
        stop(server);
    }
}

/// A check that grows fast is stopped short of its own limit by what it grows over the stop path's
/// latency, and the memory is polled faster near the limit (rc9j, lf-bench-3b: 2e76aedcb693 reached
/// 41.3 GB against its 36 GB stop point, polled every 250 ms). One that grows by 2 GB/s toward a 6 GB
/// limit never holds 6 GB.
#[test]
fn a_check_that_grows_fast_is_stopped_before_its_own_limit_not_past_it() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    let mut s = Scratch::new();
    s.cfg.concurrency = 2;
    s.cfg.memory_check_bytes = 6 * GB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_answer = lf_core::config::MemoryAnswer::Killed;
    s.cfg.memory_soft_bytes = 40 * GB;
    s.cfg.memory_hard_bytes = 50 * GB;
    s.cfg.memory_abort_bytes = 60 * GB;
    s.cfg.memory_poll_ms = 250;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, _base) = with_live_footprint(&s, &engine, &alloc, GB);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == GB);
    let text = "sleep 60000\n-- fast\n";
    let (mut children, ids) = start_each(&s, &server, &[s.file("fast.lean", text)]);
    let id = ids[0];
    let (done, most) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (d, m, al) = (done.clone(), most.clone(), alloc.clone());
    let grow = std::thread::spawn(move || {
        let t0 = Instant::now();
        while !d.load(SeqCst) {
            let b = (t0.elapsed().as_secs_f64() * 2.0 * GB as f64) as u64;
            al.set(id, b);
            m.fetch_max(b, SeqCst);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let out = wait_out(children.pop().unwrap());
    done.store(true, SeqCst);
    grow.join().unwrap();
    assert_eq!(out.code, Some(137), "{out:?}");
    let most = most.load(SeqCst);
    assert!(most < 6 * GB, "it reached {} MB of its 6144 MB limit", most >> 20);
    alloc.set(id, 0);
    stop(server);
}

/// rc9k, lf-bench-3b: the largest-first rule cut heavy checks again and again (fa81dd9dc4ca 7 times,
/// 92ea48271bf6 3 times, then "killed" for 24 h at 30.5 GB because of its neighbours) while small
/// newcomers ran on. Progress first: every check has a reservation, admission keeps them under the hard
/// limit, and at the limits the most recently started check over its reservation goes. A heavy check
/// that grows to 33 GB beside 5 small growers (3 GB each, over their 1 GB default), at PAR 6 on a 63.2
/// GB machine's limits, answers in one attempt; every check answers in at most two, none is killed, and
/// the server stays.
#[test]
fn a_heavy_check_beside_five_small_growers_keeps_its_progress_and_nobody_is_killed() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let mut s = Scratch::new();
    let ram = 63_200 * MB;
    s.cfg.concurrency = 6;
    s.cfg.memory_soft_bytes = (ram as f64 * 0.60) as u64;
    s.cfg.memory_hard_bytes = (ram as f64 * 0.70) as u64;
    s.cfg.memory_abort_bytes = (ram as f64 * 0.80) as u64;
    s.cfg.memory_check_auto = true;
    s.cfg.memory_check_bytes = s.cfg.check_limit(ram, 2 * GB);
    s.cfg.memory_check_auto = false;
    assert!(s.cfg.memory_check_bytes > 34 * GB);
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.cancel_grace_s = 10.0;
    let engine = Arc::new(FakeEngine::default());
    let alloc = Arc::new(FakeAlloc::default());
    let (server, _base) = with_live_footprint(&s, &engine, &alloc, 2 * GB);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 2 * GB);
    let heavy_text = "sleep 14000\n-- heavy\n".to_string();
    let small_texts: Vec<String> = (0..5).map(|i| format!("sleep 9000\n-- small {i}\n")).collect();
    let mut files = vec![s.file("heavy.lean", &heavy_text)];
    files.extend(small_texts.iter().enumerate().map(|(i, t)| s.file(&format!("small{i}.lean"), t)));
    // the fake allocator follows each running check: heavy by 4 GB/s up to 33 GB, the small ones by
    // 0.5 GB/s up to 3 GB, from the start of each attempt; a check that ended holds nothing
    let done = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(Mutex::new(HashMap::<String, Vec<u64>>::new()));
    let (outs, at) = std::thread::scope(|sc| {
        let (d, al, at, srv) = (&done, &alloc, &attempts, &server);
        let driver = sc.spawn(move || {
            let mut seen: HashMap<u64, (String, Instant)> = HashMap::new();
            while !d.load(SeqCst) {
                let st = status(srv);
                let rows: Vec<(u64, String)> = st
                    .get("checks")
                    .and_then(Json::as_arr)
                    .map(|a| {
                        a.iter()
                            .filter(|c| c.get("state").and_then(Json::as_str) == Some("running"))
                            .filter_map(|c| Some((c.get("id")?.as_u64()?, c.get("file")?.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                for (id, file) in &rows {
                    if !seen.contains_key(id) {
                        seen.insert(*id, (file.clone(), Instant::now()));
                        at.lock().unwrap().entry(file.clone()).or_default().push(*id);
                    }
                }
                for (id, (file, t0)) in &seen {
                    let t = t0.elapsed().as_secs_f64();
                    let b = if !rows.iter().any(|(r, _)| r == id) {
                        0.0
                    } else if file.starts_with("heavy") {
                        (4.0 * t).min(33.0)
                    } else {
                        (0.5 * t).min(3.0)
                    };
                    al.set(*id, (b * GB as f64) as u64);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let children: Vec<std::process::Child> = files.iter().map(|f| s.patient_client(120_000).arg(f).spawn().unwrap()).collect();
        let outs: Vec<Ran> = children.into_iter().map(wait_out).collect();
        done.store(true, SeqCst);
        driver.join().unwrap();
        (outs, attempts.lock().unwrap().clone())
    });
    for (o, (f, t)) in outs.iter().zip(files.iter().zip(std::iter::once(&heavy_text).chain(small_texts.iter()))) {
        assert_eq!(*o, answered(std::path::Path::new(f).file_name().unwrap().to_str().unwrap(), t), "{}", status(&server));
    }
    assert_eq!(at.get("heavy.lean").map(Vec::len), Some(1), "{at:?}");
    assert!(at.values().all(|v| v.len() <= 2), "{at:?}");
    let st = status(&server);
    assert_eq!(s.left.load(SeqCst), 0);
    assert_eq!(num(&st, &["memory", "killed"]), 0, "{st}");
    stop(server);
}
