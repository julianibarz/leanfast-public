//! End-to-end tests against the pinned stock Lean: `leanfast FILE` must be indistinguishable from
//! `lean FILE` (stdout, stderr, exit code), whichever path answers. Skipped when the toolchain is absent.

mod common;

use common::*;
use leanfastd::engines::{PipeEngine, StockEngine};
use lf_core::json::Json;
use lf_core::proto::{self, CheckMsg, Request, Response};
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

const LFENGINE: &str = "/home/claude/leanfast/lean/build/lfengine";

/// `lean ARGS` in `dir` with no `LEAN*` variables except those given.
fn stock(lean: &Path, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> Ran {
    let mut c = Command::new(lean);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("LEAN") {
            c.env_remove(k);
        }
    }
    for (k, v) in vars {
        c.env(k, v);
    }
    Ran::from(c.args(args).current_dir(dir).stdin(Stdio::null()).output().unwrap())
}

fn scratch_with(lean: &Path) -> Scratch {
    let mut s = Scratch::new();
    s.cfg.stock_lean = lean.to_path_buf();
    s.cfg.engine = "stock".into();
    s.cfg.concurrency = 2;
    s
}

const FILES: &[(&str, &str)] = &[
    ("ok.lean", "theorem t : 1 + 1 = 2 := rfl\n#eval 21 * 2\n"),
    ("bad.lean", "theorem t : 1 + 1 = 3 := rfl\n#check Nat\n"),
    ("warn.lean", "theorem t (n : Nat) : n = n := by sorry\n#print axioms t\n"),
    ("syntax.lean", "def f := (\ntheorem\n"),
    ("empty.lean", ""),
    ("unicode.lean", "#eval \"h\u{e9}llo \u{2200} \u{1F600}\"\nexample : \u{2200} n : Nat, n = n := fun _ => rfl\n"),
    ("noimport.lean", "import NoSuchModule.AtAll\n#eval 1\n"),
    ("stderr.lean", "#eval (IO.eprintln \"to stderr\" : IO Unit)\n#eval IO.println \"to stdout\"\n"),
    ("deep/Nested.Name/Mod.lean", "private def secret := 1\nexample : secret = 2 := rfl\n#check @secret\n"),
    (".dot/x.lean", "def a := 1\n#print a\ntheorem u : a = 2 := by decide\n"),
];

#[test]
fn identical_to_stock_on_every_path() {
    let Some(lean) = real_lean() else { return };
    let s = scratch_with(&lean);
    let server = s.start(Arc::new(StockEngine::new(&lean)));
    let mut expected = Vec::new();
    for (name, text) in FILES {
        s.file(name, text);
        expected.push(stock(&lean, &s.work(), &[name], &[]));
    }
    fs::write(s.work().join("latin1.lean"), b"-- caf\xe9\n#eval 1\n").unwrap();
    let latin = stock(&lean, &s.work(), &["latin1.lean"], &[]);
    assert_eq!(expected[0], Ran { stdout: "42\n".into(), stderr: String::new(), code: Some(0) });
    assert_eq!(expected[1].code, Some(1));
    assert!(expected[1].stdout.starts_with("bad.lean:1:0: error:"));

    // First pass: every request reaches the engine. Second pass: cache hits.
    for pass in 0..2 {
        for ((name, _), want) in FILES.iter().zip(&expected) {
            assert_eq!(&s.run(&[name]), want, "{name}, pass {pass}");
        }
        assert_eq!(s.run(&["latin1.lean"]), latin);
    }
    // Absolute paths print differently and are separate identities.
    let abs = s.work().join("bad.lean");
    let abs = abs.to_str().unwrap();
    let want = stock(&lean, &s.work(), &[abs], &[]);
    assert!(want.stdout.starts_with(abs));
    assert_eq!(s.run(&[abs]), want);
    assert_eq!(s.run(&[abs]), want);
    // From another directory the same file is outside the working directory.
    let other = s.dir.join("elsewhere");
    fs::create_dir_all(&other).unwrap();
    let rel = "../work/deep/Nested.Name/Mod.lean";
    let want = stock(&lean, &other, &[rel], &[]);
    let got = Ran::from(s.client().current_dir(&other).arg(rel).output().unwrap());
    assert_eq!(got, want);

    let v = s.verdicts(&server);
    let by_file = |f: &str| -> Vec<String> {
        v.iter().filter(|x| x.get("file").unwrap().as_str() == Some(f)).map(|x| x.get("path").unwrap().as_str().unwrap().to_string()).collect()
    };
    assert_eq!(by_file("ok.lean"), ["engine", "cache"]);
    assert_eq!(by_file("bad.lean"), ["engine", "cache"]);
    assert_eq!(by_file("deep/Nested.Name/Mod.lean"), ["engine", "cache"]);
    assert_eq!(by_file(abs), ["engine", "cache"]);
    // `IO.eprintln` under `#eval` ends up in a message on stdout: stock's own stderr stays empty.
    assert_eq!(by_file("stderr.lean"), ["engine", "cache"]);
    assert!(expected.iter().all(|e| e.stderr.is_empty()));
    stop(server);
}

fn with_lean_path(s: &Scratch, file: &str, path: Option<&str>) -> Ran {
    let mut c = s.client();
    if let Some(p) = path {
        c.env("LEAN_PATH", p);
    }
    Ran::from(c.arg(file).output().unwrap())
}

#[test]
fn lean_path_reaches_stock_and_only_declared_roots_are_cached() {
    let Some(lean) = real_lean() else { return };
    let mut s = scratch_with(&lean);
    // A library directory with one module, compiled by stock, and an identical copy elsewhere.
    let lib = s.dir.join("lib");
    fs::create_dir_all(&lib).unwrap();
    fs::write(lib.join("Dep.lean"), "def Dep.answer := 42\n").unwrap();
    let built = stock(&lean, &lib, &["-o", "Dep.olean", "Dep.lean"], &[]);
    assert_eq!(built.code, Some(0), "{built:?}");
    let copy = s.dir.join("copy");
    fs::create_dir_all(&copy).unwrap();
    fs::copy(lib.join("Dep.olean"), copy.join("Dep.olean")).unwrap();
    let lib = lib.to_str().unwrap().to_string();
    let copy = copy.to_str().unwrap().to_string();
    s.cfg.static_roots = vec![lib.clone()];
    let f = s.file("use.lean", "import Dep\n#eval Dep.answer\n");
    let want = stock(&lean, &s.work(), &[&f], &[("LEAN_PATH", &lib)]);
    assert_eq!(want, Ran { stdout: "42\n".into(), stderr: String::new(), code: Some(0) });
    let want_missing = stock(&lean, &s.work(), &[&f], &[]);
    assert_eq!(want_missing.code, Some(1));
    assert!(want_missing.stderr.is_empty());

    let server = s.start(Arc::new(StockEngine::new(&lean)));
    assert_eq!(with_lean_path(&s, &f, Some(&lib)), want);
    assert_eq!(with_lean_path(&s, &f, Some(&lib)), want);
    // Without the library the import fails: a verdict like any other, under its own identity.
    assert_eq!(with_lean_path(&s, &f, None), want_missing);
    assert_eq!(with_lean_path(&s, &f, None), want_missing);
    // A root that is not declared static is answered by the engine every time.
    assert_eq!(with_lean_path(&s, &f, Some(&copy)), want);
    assert_eq!(with_lean_path(&s, &f, Some(&copy)), want);
    assert_eq!(paths(&s.verdicts(&server)), ["engine", "cache", "engine", "cache", "engine", "engine"]);
    stop(server);

    // A server configured for one search path serves no other one.
    s.cfg.expected_lean_path = Some(lib.clone());
    let server = s.start(Arc::new(StockEngine::new(&lean)));
    assert_eq!(with_lean_path(&s, &f, Some(&lib)), want);
    let refused = |seq: u64| killed(70, &format!("not served: LEAN_PATH differs from the configured one (request {seq}); this file could not be checked"));
    assert_eq!(with_lean_path(&s, &f, None), refused(2));
    assert_eq!(with_lean_path(&s, &f, Some(&copy)), refused(3));
    assert_eq!(paths(&s.verdicts(&server))[6..], ["cache", "error", "error"]);
    stop(server);
}

#[test]
fn twenty_concurrent_clients_with_stock() {
    let Some(lean) = real_lean() else { return };
    let s = scratch_with(&lean);
    let server = s.start(Arc::new(StockEngine::new(&lean)));
    let names: Vec<String> = (0..10).map(|i| format!("c{i}.lean")).collect();
    let mut want = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let text = if i % 2 == 0 {
            format!("#eval {i} * 1000 + 7\ntheorem t{i} : {i} = {i} := rfl\n")
        } else {
            format!("#eval {i}\ntheorem t{i} : {i} = {} := rfl\n", i + 1)
        };
        s.file(name, &text);
        want.push(stock(&lean, &s.work(), &[name], &[]));
    }
    // Each file twice, all twenty at once: ten checks run, ten join or hit the cache.
    let children: Vec<_> = names.iter().chain(names.iter()).map(|n| s.spawn(&[n])).collect();
    for (i, child) in children.into_iter().enumerate() {
        assert_eq!(Ran::from(child.wait_with_output().unwrap()), want[i % 10], "{}", names[i % 10]);
    }
    let st = status(&server);
    assert_eq!(num(&st, &["counters", "engine_runs"]), 10);
    assert_eq!(num(&st, &["counters", "requests"]), 20);
    assert_eq!(num(&st, &["counters", "errors"]), 0);
    stop(server);
}

fn raw_check(socket: &Path, msg: CheckMsg) -> Response {
    let mut c = UnixStream::connect(socket).unwrap();
    c.write_all(&Request::Check(msg).encode()).unwrap();
    loop {
        let payload = proto::read_frame(&mut c, proto::RESPONSE_MAGIC).unwrap();
        match Response::decode(&payload).unwrap() {
            Response::Heartbeat => continue,
            r => return r,
        }
    }
}

#[test]
fn stock_engine_declines_when_the_file_on_disk_is_not_what_the_client_read() {
    let Some(lean) = real_lean() else { return };
    let s = scratch_with(&lean);
    let server = s.start(Arc::new(StockEngine::new(&lean)));
    s.file("a.lean", "#eval 1\n");
    let msg = |contents: &[u8]| CheckMsg {
        argv: vec!["a.lean".into()],
        cwd: s.work().to_str().unwrap().into(),
        env: vec![],
        main_module: Some("a".into()),
        contents: contents.to_vec(),
    };
    // The client read an older version than the one now on disk.
    assert!(matches!(raw_check(&s.cfg.socket, msg(b"#eval 2\n")), Response::Killed { exit_code: 70, .. }));
    assert_eq!(raw_check(&s.cfg.socket, msg(b"#eval 1\n")), Response::Verdict { exit_code: 0, stdout: b"1\n".to_vec() });
    // And the declined request left nothing in the cache.
    assert!(matches!(raw_check(&s.cfg.socket, msg(b"#eval 2\n")), Response::Killed { exit_code: 70, .. }));
    server.flush();
    assert_eq!(num(&status(&server), &["cache", "entries"]), 1);
    stop(server);
}

fn audit_lines(store: &Path, file: &str) -> Vec<Json> {
    match fs::read_to_string(store.join("audit").join(file)) {
        Ok(t) => t.lines().map(|l| Json::parse(l).unwrap()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn audit_rechecks_marked_rejections_with_stock() {
    let Some(lean) = real_lean() else { return };
    let mut s = scratch_with(&lean);
    s.cfg.audit_fraction = 1.0;
    let server = s.start(Arc::new(StockEngine::new(&lean)));
    let bad = "theorem t : 1 + 1 = 3 := rfl\n";
    let inside = s.file("sub/.x/Inside.lean", &format!("private def p := 1\nexample : p = 2 := rfl\n{bad}"));
    let outside: PathBuf = s.dir.join("outside.lean");
    fs::write(&outside, bad).unwrap();
    let ok = s.file("fine.lean", "#eval 1\n");
    let abs_inside = s.work().join("abs.lean");
    fs::write(&abs_inside, bad).unwrap();
    for f in [inside.as_str(), outside.to_str().unwrap(), ok.as_str(), abs_inside.to_str().unwrap()] {
        s.run(&[f]);
        s.run(&[f]);
    }
    server.flush();
    let pending = s.cfg.store.join("audit/pending");
    assert_eq!(fs::read_dir(&pending).unwrap().count(), 3, "one record per rejected identity, none for the accept");
    let marked: Vec<bool> = s.verdicts(&server).iter().map(|v| v.get("audit").is_some()).collect();
    assert_eq!(marked, [true, true, true, true, false, false, true, true]);

    // One file is still as it was (checked in place); the others have changed since (checked from a
    // copy that keeps the module name, with the path mapped back).
    fs::write(s.work().join(&inside), "-- edited since\n").unwrap();
    fs::write(&outside, "-- edited since\n").unwrap();
    let mut log = Vec::new();
    let sum = leanfastd::audit::run_audit(&s.cfg, None, &mut log).unwrap();
    let log = String::from_utf8(log).unwrap();
    assert_eq!((sum.audited, sum.agreed, sum.disagreed, sum.inconclusive), (3, 3, 0, 0), "{log}");
    let results = audit_lines(&s.cfg.store, "results.jsonl");
    let mut methods: Vec<&str> = results.iter().map(|r| r.get("method").unwrap().as_str().unwrap()).collect();
    methods.sort();
    assert_eq!(methods, ["copy", "copy", "in place"]);
    assert_eq!(fs::read_dir(&pending).unwrap().count(), 0);
    // Nothing left to do the second time.
    assert_eq!(leanfastd::audit::run_audit(&s.cfg, None, &mut Vec::new()).unwrap().audited, 0);
    // An identity that was audited is not queued again.
    s.run(&[abs_inside.to_str().unwrap()]);
    server.flush();
    assert_eq!(fs::read_dir(&pending).unwrap().count(), 0);
    stop(server);
}

#[test]
fn audit_records_a_disagreement() {
    let Some(lean) = real_lean() else { return };
    let mut s = scratch_with(&lean);
    s.cfg.audit_fraction = 1.0;
    // An engine whose output for a rejected file is not what stock prints.
    let server = s.start(Arc::new(FakeEngine::default()));
    let f = s.file("wrong.lean", "exit 1\n");
    let ours = s.run(&[&f]);
    assert_eq!(ours, Ran { stdout: FakeEngine::output("wrong.lean", "exit 1\n"), stderr: String::new(), code: Some(1) });
    stop(server);
    let truth = stock(&lean, &s.work(), &[&f], &[]);
    assert_eq!(truth.code, Some(1));
    assert_ne!(truth.stdout, ours.stdout);

    let mut log = Vec::new();
    let sum = leanfastd::audit::run_audit(&s.cfg, None, &mut log).unwrap();
    assert_eq!((sum.audited, sum.agreed, sum.disagreed), (1, 0, 1), "{}", String::from_utf8_lossy(&log));
    let d = audit_lines(&s.cfg.store, "disagreements.jsonl");
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].get("file").unwrap().as_str(), Some("wrong.lean"));
    assert_eq!(d[0].get("code").unwrap().as_i64(), Some(1));
    assert_eq!(d[0].get("stock_code").unwrap().as_i64(), Some(1));
    assert_eq!(d[0].get("stock").unwrap().as_str(), Some(truth.stdout.as_str()));
    assert_eq!(d[0].get("ours").unwrap().as_str(), Some(ours.stdout.as_str()));
    assert_eq!(fs::read_dir(s.cfg.store.join("audit/disagreed")).unwrap().count(), 1);
}

#[test]
fn pipe_engine_end_to_end() {
    let Some(lean) = real_lean() else { return };
    if !Path::new(LFENGINE).exists() {
        eprintln!("skipped: no {LFENGINE}");
        return;
    }
    let mut s = scratch_with(&lean);
    s.cfg.engine = "pipe".into();
    s.cfg.concurrency = 2;
    let sysroot = lean.parent().unwrap().parent().unwrap().to_str().unwrap().to_string();
    let decl_store = s.dir.join("decl");
    let engine = PipeEngine::new(
        vec![LFENGINE.to_string(), "serve".into(), decl_store.to_str().unwrap().into()],
        Some(sysroot),
        s.dir.join("pipe-scratch"),
        2,
    )
    .unwrap();
    let server = s.start(Arc::new(engine));
    // `lfengine serve` always uses the module name `_stdin`, which is what stock uses for a file outside
    // the working directory; so the client runs from a sibling directory.
    let cwd = s.dir.join("elsewhere");
    fs::create_dir_all(&cwd).unwrap();
    let run = |name: &str| Ran::from(s.client().current_dir(&cwd).arg(name).output().unwrap());
    for (name, text) in &FILES[..6] {
        s.file(name, text);
        let rel = format!("../work/{name}");
        let want = stock(&lean, &cwd, &[&rel], &[]);
        assert_eq!(run(&rel), want, "{name}");
        assert_eq!(run(&rel), want, "{name} (cached)");
    }
    // An edited version of a file: the engine reuses what it can, the output still equals stock's.
    s.file("ok.lean", "theorem t : 1 + 1 = 2 := rfl\n#eval 21 * 2\ntheorem u : 2 + 2 = 5 := rfl\n");
    assert_eq!(run("../work/ok.lean"), stock(&lean, &cwd, &["../work/ok.lean"], &[]));
    // A file inside the working directory needs a module name the pipe engine cannot set: declined,
    // twice, so it cannot be checked.
    let inside = "inside.lean";
    fs::write(cwd.join(inside), "#eval 3\n").unwrap();
    assert_eq!(run(inside), internal_error("the engine declined: the pipe engine cannot set the main module name (check 9)"));

    let v = s.verdicts(&server);
    let p = paths(&v);
    assert_eq!(p.iter().filter(|x| *x == "engine").count(), 7, "{p:?}");
    assert_eq!(p.iter().filter(|x| *x == "cache").count(), 6, "{p:?}");
    assert_eq!(p[p.len() - 2..], ["rerun", "error"]);
    let stats = v.iter().find(|x| x.get("path").unwrap().as_str() == Some("engine")).unwrap().get("stats").unwrap().clone();
    assert!(stats.get("cmds").is_some(), "engine stats reach the verdict log: {stats}");

    // Cancelling kills the engine process; the next check gets a new one.
    s.file("slow.lean", "example : True := by\n  sleep 60000\n  trivial\n");
    let child = s.client().current_dir(&cwd).arg("../work/slow.lean").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for("the check to start", || num(&status(&server), &["running"]) == 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let st = status(&server);
    let id = st.get("checks").unwrap().as_arr().unwrap()[0].get("id").unwrap().as_u64().unwrap();
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id)).unwrap();
    assert_eq!(Ran::from(child.wait_with_output().unwrap()), killed(130, "killed: cancelled"));
    wait_for("the worker to be free", || num(&status(&server), &["running"]) == 0);
    assert_eq!(run("../work/bad.lean"), stock(&lean, &cwd, &["../work/bad.lean"], &[]));
    s.file("after.lean", "#eval 99\n");
    assert_eq!(run("../work/after.lean"), stock(&lean, &cwd, &["../work/after.lean"], &[]));
    stop(server);
}
