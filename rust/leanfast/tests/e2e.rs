//! End-to-end tests: the real `leanfast` client binary against an in-process server with a scripted
//! engine. No client runs stock Lean on any path: the fake stock binary notes every run, and every
//! test's scratch directory checks that there was none (`Scratch::drop`).

mod common;

use common::*;
use leanfastd::{InFlightInfo, ServerOptions};
use lf_core::config::MemoryAnswer;
use lf_core::json::Json;
use lf_core::proto::{Request, Response};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn verdict_of(name: &str, contents: &str, code: i32) -> Ran {
    Ran { stdout: FakeEngine::output(name, contents), stderr: String::new(), code: Some(code) }
}

#[test]
fn verdict_then_cache_hit() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "exit 1\ntheorem t : False := sorry\n");
    let want = verdict_of("a.lean", "exit 1\ntheorem t : False := sorry\n", 1);

    assert_eq!(s.run(&[&f]), want);
    assert_eq!(s.run(&[&f]), want);
    assert_eq!(s.run(&[&f]), want);
    assert_eq!(engine.calls.load(SeqCst), 1);

    // Any change of the bytes is a different identity.
    let g = s.file("a.lean", "exit 0\n");
    assert_eq!(s.run(&[&g]), verdict_of("a.lean", "exit 0\n", 0));
    assert_eq!(engine.calls.load(SeqCst), 2);
    // The same bytes under another name too: the name appears in the output.
    let h = s.file("b.lean", "exit 0\n");
    assert_eq!(s.run(&[&h]), verdict_of("b.lean", "exit 0\n", 0));
    assert_eq!(engine.calls.load(SeqCst), 3);

    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "cache", "engine", "engine"]);
    assert_eq!(v[0].get("code").unwrap().as_i64(), Some(1));
    assert_eq!(v[0].get("file").unwrap().as_str(), Some("a.lean"));
    assert_eq!(v[0].get("stats").unwrap().get("fake").unwrap().as_bool(), Some(true));
    assert_eq!(v[0].get("key"), v[1].get("key"));
    assert_ne!(v[0].get("key"), v[3].get("key"));
    let st = status(&server);
    assert_eq!(num(&st, &["cache", "entries"]), 3);
    assert_eq!(num(&st, &["cache", "hits"]), 2);
    stop(server);
}

#[test]
fn without_the_result_cache_every_request_is_checked_and_nothing_is_stored() {
    let mut s = Scratch::new();
    s.cfg.result_cache = false;
    // an entry a check could have planted in the store is not read either
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "exit 1\n");
    let want = verdict_of("a.lean", "exit 1\n", 1);
    for n in 1..=3 {
        assert_eq!(s.run(&[&f]), want);
        assert_eq!(engine.calls.load(SeqCst), n);
    }
    assert_eq!(paths(&s.verdicts(&server)), ["engine", "engine", "engine"]);
    let st = status(&server);
    assert_eq!((num(&st, &["cache", "entries"]), num(&st, &["cache", "hits"]), num(&st, &["cache", "writes"])), (0, 0, 0));
    stop(server);
    let objects = s.cfg.store.join("objects");
    let n = std::fs::read_dir(&objects).map_or(0, |d| d.flatten().count());
    assert_eq!(n, 0, "{objects:?} holds entries");
}

#[test]
fn cache_survives_restart_and_rejects_damaged_entries() {
    let s = Scratch::new();
    let f = s.file("a.lean", "persist\n");
    let want = verdict_of("a.lean", "persist\n", 0);
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    assert_eq!(s.run(&[&f]), want);
    stop(server);

    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    assert_eq!(s.run(&[&f]), want);
    assert_eq!(engine.calls.load(SeqCst), 0, "served from the store written by the first server");
    // The index is rebuilt by the writer thread while requests are already being answered.
    server.flush();
    assert_eq!(num(&status(&server), &["cache", "entries"]), 1);

    // Flip one byte of the stored entry: it must not be served, and the check runs again.
    let mut objects = Vec::new();
    for l1 in fs::read_dir(s.cfg.store.join("objects")).unwrap().flatten() {
        for l2 in fs::read_dir(l1.path()).unwrap().flatten() {
            objects.extend(fs::read_dir(l2.path()).unwrap().flatten().map(|e| e.path()));
        }
    }
    assert_eq!(objects.len(), 1);
    let mut bytes = fs::read(&objects[0]).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x20;
    fs::write(&objects[0], bytes).unwrap();
    assert_eq!(s.run(&[&f]), want);
    assert_eq!(engine.calls.load(SeqCst), 1);
    assert_eq!(num(&status(&server), &["cache", "corrupt"]), 1);
    assert_eq!(s.run(&[&f]), want);
    assert_eq!(engine.calls.load(SeqCst), 1);
    stop(server);
}

#[test]
fn without_a_server_the_client_answers_75_and_no_verdict() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    // No server was ever started: no socket file.
    assert_eq!(s.run(&[&f]), s.no_server(0));
    // A server that has shut down: the socket is gone again.
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    stop(server);
    assert_eq!(s.run(&[&f]), s.no_server(0));
    // A stale socket file nobody listens on.
    let l = std::os::unix::net::UnixListener::bind(&s.cfg.socket).unwrap();
    drop(l);
    assert!(s.cfg.socket.exists());
    assert_eq!(s.run(&[&f]), s.no_server(0));
    // A new server replaces the stale socket file.
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    assert!(leanfastd::Server::start(s.cfg.clone(), Arc::new(FakeEngine::default())).is_err(), "one server per socket");
    stop(server);
}

#[test]
fn socket_and_spool_are_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Scratch::new();
    s.cfg.socket = s.dir.join("run/sock/s");
    s.cfg.spool = Some(s.dir.join("run/spool"));
    let server = s.start(Arc::new(FakeEngine::default()));
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&s.dir.join("run/sock")), 0o700);
    assert_eq!(mode(&s.dir.join("run/spool")), 0o700);
    assert_eq!(mode(&s.cfg.socket), 0o600);
    let f = s.file("a.lean", "x\n");
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    stop(server);
}

#[test]
fn a_server_that_dies_mid_request_or_answers_garbage_gives_no_verdict() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    // A listener that accepts and closes without answering, and one that answers garbage.
    for garbage in [false, true] {
        let _ = fs::remove_file(&s.cfg.socket);
        let l = std::os::unix::net::UnixListener::bind(&s.cfg.socket).unwrap();
        let h = thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut c, _) = l.accept().unwrap();
            let mut head = [0u8; 8];
            c.read_exact(&mut head).unwrap();
            if garbage {
                c.write_all(b"HTTP/1.1 500 nope\r\n\r\n").unwrap();
            }
        });
        let want = if garbage { internal_error("socket read: bad magic") } else { s.no_server(0) };
        assert_eq!(s.run(&[&f]), want);
        h.join().unwrap();
    }
}

#[test]
fn other_arguments_are_refused_with_64() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "x\n");
    let usage = |why: &str| {
        killed(64, &format!("not served: {why}; only `lean FILE` is served, with at most -D NAME=VALUE, -DNAME=VALUE, -j N, -jN, --threads N, --threads=N, -M N, -MN, --memory N or --memory=N, and a module compile's -o, -i, -c, -R/--root, --setup and --json"))
    };
    let cases: [(&[&str], &str); 8] = [
        (&[], "no file"),
        (&["--version"], "the option --version is not supported"),
        (&[&f, "--stats"], "the option --stats is not supported"),
        (&["-b", "x.bc", &f], "the option -b is not supported"),
        (&["a.lean", "b.lean"], "more than one file"),
        (&[&f, "-M"], "-M needs a value"),
        (&["-o", &f, "--plugin=x.so"], "the option --plugin=x.so is not supported"),
        (&[&f, "--threads"], "--threads needs a value"),
    ];
    for (args, why) in cases {
        assert_eq!(s.run(args), usage(why), "{args:?}");
    }
    // A value that is not a number: stock's error, exit 1.
    let numeric: [(&[&str], char); 7] = [
        (&["-M", "x", &f], 'M'), (&["--memory", &f], 'M'), (&["--memory=", &f], 'M'), (&["-M12x", &f], 'M'),
        (&["-j", &f], 'j'), (&["--threads=x", &f], 'j'), (&["-j-1", &f], 'j'),
    ];
    for (args, letter) in numeric {
        let stderr = format!("error: expected numeric argument for option '-{letter}'\n");
        assert_eq!(s.run(args), Ran { stdout: String::new(), stderr, code: Some(1) }, "{args:?}");
    }
    assert_eq!(engine.calls.load(SeqCst), 0);
    stop(server);
}

#[test]
fn the_client_source_never_runs_stock_lean() {
    let src = include_str!("../src/main.rs");
    for word in ["Command", "exec", "spawn", "stock_lean", "STOCK_LEAN", "execv", "posix_spawn", "fork"] {
        let code: Vec<&str> = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect();
        assert!(!code.iter().any(|l| l.contains(word)), "the client mentions {word}");
    }
}

#[test]
fn a_request_outside_the_configured_environment_is_not_served() {
    let mut s = Scratch::new();
    s.cfg.static_roots = vec!["/expected/**".into()];
    s.cfg.expected_lean_path = Some("/expected/lib".into());
    s.cfg.expected_cwd = Some(s.work().to_str().unwrap().to_string());
    s.cfg.env_expected = vec![("LEAN_SYSROOT".into(), "/tc".into())];
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "x\n");
    let run = |vars: &[(&str, &str)], dir: Option<&std::path::Path>| {
        let mut c = s.client();
        for (k, v) in vars {
            c.env(k, v);
        }
        if let Some(d) = dir {
            c.current_dir(d);
        }
        Ran::from(c.arg(&f).output().unwrap())
    };
    let ok = verdict_of("a.lean", "x\n", 0);
    let path = ("LEAN_PATH", "/expected/lib");
    let sysroot = ("LEAN_SYSROOT", "/tc");
    assert_eq!(run(&[path, sysroot], None), ok);
    // The thread count does not change a result: same identity.
    assert_eq!(run(&[path, sysroot, ("LEAN_NUM_THREADS", "3")], None), ok);
    let refused = |why: &str, seq: u64| killed(70, &format!("not served: {why} (request {seq}); this file could not be checked"));
    let lean_path = "LEAN_PATH differs from the configured one";
    let sysroot_differs = "LEAN_SYSROOT differs from the configured value";
    assert_eq!(run(&[("LEAN_PATH", "/other/lib"), sysroot], None), refused(lean_path, 3));
    assert_eq!(run(&[sysroot], None), refused(lean_path, 4));
    assert_eq!(run(&[path, ("LEAN_SYSROOT", "/other")], None), refused(sysroot_differs, 5));
    assert_eq!(run(&[path], None), refused(sysroot_differs, 6));
    // Same file, same variables, other working directory.
    let other = s.dir.join("elsewhere");
    fs::create_dir_all(&other).unwrap();
    fs::copy(s.work().join("a.lean"), other.join("a.lean")).unwrap();
    assert_eq!(run(&[path, sysroot], Some(&other)), refused("cwd differs from the configured one", 7));
    // Any other LEAN_ variable is part of the identity: a new check, cached under its own key.
    assert_eq!(run(&[path, sysroot, ("LEAN_ABORT_ON_PANIC", "1")], None), ok);
    assert_eq!(run(&[path, sysroot, ("LEAN_ABORT_ON_PANIC", "1")], None), ok);

    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "error", "error", "error", "error", "error", "engine", "cache"]);
    assert!(v[2..7].iter().all(|l| num(l, &["code"]) == 70));
    assert!(v[2].get("reason").unwrap().as_str().unwrap().contains("LEAN_PATH"));
    assert!(v[4].get("reason").unwrap().as_str().unwrap().contains("LEAN_SYSROOT"));
    assert!(v[6].get("reason").unwrap().as_str().unwrap().contains("cwd"));
    assert_ne!(v[0].get("key"), v[7].get("key"));
    assert_eq!(engine.calls.load(SeqCst), 2);
    stop(server);
}

fn deps_labels(verdicts: &[Json]) -> Vec<String> {
    verdicts.iter().map(|v| v.get("deps").and_then(Json::as_str).unwrap_or("?").to_string()).collect()
}

#[test]
fn search_path_roots_decide_what_may_be_cached() {
    // Without an engine fingerprint, a result is reused only when every LEAN_PATH root is declared
    // static; a root outside that set (an overlay directory) sends every request to the engine.
    let mut s = Scratch::new();
    let dir = s.dir.to_str().unwrap().to_string();
    s.cfg.static_roots = vec![format!("{dir}/static-*")];
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "x\n");
    let ok = verdict_of("a.lean", "x\n", 0);
    let run = |lean_path: Option<String>| {
        let mut c = s.client();
        if let Some(p) = lean_path {
            c.env("LEAN_PATH", p);
        }
        Ran::from(c.arg(&f).output().unwrap())
    };
    let a = format!("{dir}/static-a");
    let b = format!("{dir}/static-b");
    let overlay = format!("{dir}/overlay-1");
    let steps = [
        (Some(a.clone()), 1),
        (Some(a.clone()), 1),
        (Some(b.clone()), 2),
        (Some(format!("{a}:{b}")), 3),
        (Some(format!("{a}:{b}")), 3),
        (Some(format!("{overlay}:{a}")), 4),
        (Some(format!("{overlay}:{a}")), 5),
        (None, 6),
        (None, 6),
    ];
    for (lean_path, calls) in steps {
        assert_eq!(run(lean_path.clone()), ok);
        assert_eq!(engine.calls.load(SeqCst), calls, "after LEAN_PATH={lean_path:?}");
    }
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "engine", "engine", "cache", "engine", "engine", "engine", "cache"]);
    assert_eq!(deps_labels(&v), ["static", "static", "static", "static", "static", "unknown", "unknown", "static", "static"]);
    let st = status(&server);
    assert_eq!(num(&st, &["counters", "uncacheable"]), 2);
    assert_eq!(num(&st, &["cache", "entries"]), 4);
    stop(server);
}

#[test]
fn an_engine_fingerprint_identifies_overlays_by_content() {
    // The scripted engine fingerprints each LEAN_PATH root by the file `content` inside it.
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::with_fingerprints());
    let server = s.start(engine.clone());
    let file = s.dir.join("problem.lean");
    fs::write(&file, "x\n").unwrap();
    let file = file.to_str().unwrap().to_string();
    let overlay = |name: &str, content: &str| {
        let d = s.dir.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("content"), content).unwrap();
        d
    };
    let one = overlay("overlay-1", "A");
    let two = overlay("overlay-2", "A");
    let three = overlay("overlay-3", "B");
    let run = |root: &std::path::Path, cwd: &std::path::Path| {
        let mut c = s.client();
        c.env("LEAN_PATH", root).current_dir(cwd).arg(&file);
        Ran::from(c.output().unwrap())
    };
    let ok = verdict_of(&file, "x\n", 0);
    assert_eq!(run(&one, &s.work()), ok);
    // Another overlay path with the same content, and another working directory: the same check.
    assert_eq!(run(&two, &s.work()), ok);
    assert_eq!(run(&two, &one), ok);
    assert_eq!(engine.calls.load(SeqCst), 1);
    // Other content: another check.
    assert_eq!(run(&three, &s.work()), ok);
    assert_eq!(engine.calls.load(SeqCst), 2);
    // Content changed in place under an unchanged path: another check.
    fs::write(one.join("content"), "C").unwrap();
    assert_eq!(run(&one, &s.work()), ok);
    assert_eq!(engine.calls.load(SeqCst), 3);
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "cache", "engine", "engine"]);
    assert_eq!(deps_labels(&v), ["fingerprint"; 5]);
    stop(server);
}

/// A server whose engine gets its dependency fingerprint from the file system, a problem file given
/// by its absolute path, and a search path of an overlay, a static root and a project's build directory.
struct ByContentRig {
    s: Scratch,
    engine: Arc<FakeEngine>,
    server: leanfastd::Server,
    file: String,
    static_root: std::path::PathBuf,
    project: std::path::PathBuf,
}

impl ByContentRig {
    fn new() -> ByContentRig {
        ByContentRig::with(|_| {})
    }

    fn with(settings: impl FnOnce(&mut lf_core::config::Config)) -> ByContentRig {
        let mut s = Scratch::new();
        settings(&mut s.cfg);
        let engine = Arc::new(FakeEngine::default());
        let server = s.start(leanfastd::by_content::ByContent::new(engine.clone(), &s.cfg));
        let static_root = s.dir.join("proj/.lake/packages/Dep/.lake/build/lib/lean");
        let project = s.dir.join("proj/.lake/build/lib/lean");
        for (root, module) in [(&static_root, "Dep"), (&project, "Proj")] {
            fs::create_dir_all(root.join(module)).unwrap();
            fs::write(root.join(module).join("Basic.olean"), module).unwrap();
        }
        let file = s.dir.join("problem.lean").to_str().unwrap().to_string();
        ByContentRig { s, engine, server, file, static_root, project }
    }

    fn overlay(&self, name: &str, content: &str) -> std::path::PathBuf {
        let d = self.s.dir.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("Over.olean"), content).unwrap();
        d
    }

    fn lean_path(&self, overlay: &std::path::Path) -> String {
        format!("{}:{}:{}", overlay.display(), self.static_root.display(), self.project.display())
    }

    fn client(&self, overlay: &std::path::Path) -> std::process::Command {
        let mut c = self.s.client();
        c.env("LEAN_PATH", self.lean_path(overlay)).arg(&self.file);
        c
    }

    fn run(&self, overlay: &std::path::Path) -> Ran {
        Ran::from(self.client(overlay).output().unwrap())
    }
}

#[test]
fn search_path_roots_are_fingerprinted_by_content_from_the_file_system() {
    let r = ByContentRig::new();
    fs::write(&r.file, "x\n").unwrap();
    let ok = verdict_of(&r.file, "x\n", 0);
    let (one, two, three) = (r.overlay("overlay-1", "A"), r.overlay("overlay-2", "A"), r.overlay("overlay-3", "B"));
    assert_eq!(r.run(&one), ok);
    // Another overlay path with the same files, and another working directory: the same check.
    assert_eq!(r.run(&two), ok);
    assert_eq!(Ran::from(r.client(&two).current_dir(&one).output().unwrap()), ok);
    assert_eq!(r.engine.calls.load(SeqCst), 1);
    // Other content in the overlay, or in the project's build directory: another check.
    assert_eq!(r.run(&three), ok);
    assert_eq!(r.engine.calls.load(SeqCst), 2);
    fs::write(r.project.join("Proj/Basic.olean"), "rebuilt").unwrap();
    assert_eq!(r.run(&one), ok);
    assert_eq!(r.run(&two), ok);
    assert_eq!(r.engine.calls.load(SeqCst), 3);
    // A static root is not read, but a file rebuilt under it is a new dependency once the root's
    // generation is taken again (at most a second later).
    fs::write(r.static_root.join("Dep/Basic.olean"), "changed").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(r.run(&one), ok);
    assert_eq!(r.engine.calls.load(SeqCst), 4);
    // Static roots alone are identified the same way.
    let mut c = r.s.client();
    assert_eq!(Ran::from(c.env("LEAN_PATH", &r.static_root).arg(&r.file).output().unwrap()), ok);
    let v = r.s.verdicts(&r.server);
    assert_eq!(paths(&v), ["engine", "cache", "cache", "engine", "engine", "cache", "engine", "engine"]);
    assert_eq!(deps_labels(&v), ["fingerprint"; 8]);
    // The fingerprint read the overlay's and the project's files for this request.
    assert!(num(&v[0], &["deps_files", "hashed"]) >= 2, "{}", v[0]);
    let st = status(&r.server);
    assert_eq!(num(&st, &["counters", "uncacheable"]), 0);
    assert!(num(&st, &["engine", "deps", "files_hashed"]) > 0, "{st}");
    stop(r.server);
}

/// Stops the rig's server, which writes what it remembers, and starts another on the same store.
fn restart(r: ByContentRig) -> ByContentRig {
    stop(r.server);
    let server = r.s.start(leanfastd::by_content::ByContent::new(r.engine.clone(), &r.s.cfg));
    ByContentRig { server, ..r }
}

#[test]
fn remembered_content_hashes_outlive_a_restart_and_the_warm_up_fills_them() {
    let r = ByContentRig::with(|cfg| cfg.warm_headers = 1);
    let text = "import Over\nx\n";
    fs::write(&r.file, text).unwrap();
    let ok = verdict_of(&r.file, text, 0);
    let one = r.overlay("overlay-1", "A");
    // A file changed in the last two seconds is hashed every time and never remembered.
    std::thread::sleep(Duration::from_millis(3100));
    assert_eq!(r.run(&one), ok);
    // Read on the request thread, found remembered by the second look after the check.
    let deps = |r: &ByContentRig, name: &str| num(&status(&r.server), &["engine", "deps", name]);
    assert_eq!((deps(&r, "files_hashed"), deps(&r, "files_remembered")), (2, 2));
    let r = restart(r);
    let saved = r.s.cfg.store.join("deps-hashes.bin");
    assert!(saved.exists());

    // The next server knows both files: the warm-up and the client's check hash nothing.
    wait_for("the warm-up", || warm_status(&r.server, "done") == 1);
    assert_eq!((deps(&r, "loaded"), deps(&r, "files_hashed"), deps(&r, "files_remembered")), (2, 0, 2));
    assert_eq!(r.run(&one), ok);
    let v = r.s.verdicts(&r.server);
    let last = v.last().unwrap();
    assert_eq!(last.get("path").unwrap().as_str(), Some("cache"));
    assert_eq!((num(last, &["deps_files", "hashed"]), num(last, &["deps_files", "remembered"]), num(last, &["deps_files", "bytes"])), (0, 2, 0));
    assert!(last.get("deps_files").unwrap().get("walk_ms").unwrap().as_f64().is_some(), "{last}");

    // A changed file is read again, and the check is another one.
    fs::write(r.project.join("Proj/Basic.olean"), "rebuilt").unwrap();
    assert_eq!(r.run(&one), ok);
    let v = r.s.verdicts(&r.server);
    let last = v.last().unwrap();
    assert_eq!(last.get("path").unwrap().as_str(), Some("engine"));
    assert_eq!((num(last, &["deps_files", "hashed"]), num(last, &["deps_files", "remembered"]), num(last, &["deps_files", "bytes"])), (1, 1, 7));

    // Without the file, the warm-up of the next server reads the header's roots before any request.
    stop(r.server);
    fs::remove_file(&saved).unwrap();
    let server = r.s.start(leanfastd::by_content::ByContent::new(r.engine.clone(), &r.s.cfg));
    let r = ByContentRig { server, ..r };
    wait_for("the warm-up", || warm_status(&r.server, "done") == 1);
    assert_eq!((deps(&r, "loaded"), deps(&r, "files_hashed"), deps(&r, "fingerprints")), (0, 2, 1));
    assert_eq!(num(&status(&r.server), &["counters", "requests"]), 0);
    stop(r.server);
}

#[test]
fn with_content_fingerprints_turned_off_such_a_search_path_is_not_cached() {
    let r = ByContentRig::with(|cfg| cfg.deps_by_content = false);
    fs::write(&r.file, "x\n").unwrap();
    let one = r.overlay("overlay-1", "A");
    let ok = verdict_of(&r.file, "x\n", 0);
    assert_eq!(r.run(&one), ok);
    assert_eq!(r.run(&one), ok);
    assert_eq!(r.engine.calls.load(SeqCst), 2);
    assert_eq!(deps_labels(&r.s.verdicts(&r.server)), ["unknown", "unknown"]);
    stop(r.server);
}

#[test]
fn a_result_that_names_the_search_path_or_saw_it_change_is_not_stored() {
    let r = ByContentRig::new();
    let one = r.overlay("overlay-1", "A");
    let counter = |name: &str| num(&status(&r.server), &["counters", name]);

    // The message for an import that is not found prints the search path, and the key does not hold
    // that text: such a result is given to its client and to nobody else.
    fs::write(&r.file, "printpath\n").unwrap();
    let named = Ran { stdout: format!("search path: {}\n", r.lean_path(&one)), stderr: String::new(), code: Some(1) };
    assert_eq!(r.run(&one), named);
    assert_eq!(r.run(&one), named);
    assert_eq!((r.engine.calls.load(SeqCst), counter("path_in_output")), (2, 2));
    // Two requests that share the check may spell the path differently: the one that spells it as the
    // check did gets the answer, the other one sends its request again and gets a check of its own.
    // The check runs long enough for the second request to join it on a loaded machine.
    fs::write(&r.file, "printpath 3000\n").unwrap();
    let two = r.overlay("overlay-2", "A");
    let first = r.client(&one).stdout(std::process::Stdio::piped()).spawn().unwrap();
    wait_for("the check to start", || running_ids(&r.server).len() == 1);
    let second = r.client(&two).env("LEANFAST_WAIT_MS", "10000").stdout(std::process::Stdio::piped()).spawn().unwrap();
    wait_for("the second request to join", || counter("joined") == 1);
    let named_two = Ran { stdout: format!("search path: {}\n", r.lean_path(&two)), stderr: String::new(), code: Some(1) };
    assert_eq!((wait_out(first), wait_out(second)), (named, named_two));
    assert_eq!(paths(&r.s.verdicts(&r.server))[2..], ["engine", "retry", "engine"]);

    // A file under the search path changes while the check runs: the result is not stored.
    let over = one.join("Over.olean");
    let text = format!("rewrite {}\n", over.display());
    fs::write(&r.file, &text).unwrap();
    let ok = verdict_of(&r.file, &text, 0);
    assert_eq!(r.run(&one), ok);
    assert_eq!(counter("deps_changed"), 1);
    // The second run finds what the first one wrote, and writes the same again: stored.
    assert_eq!(r.run(&one), ok);
    assert_eq!(r.run(&one), ok);
    assert_eq!(counter("deps_changed"), 1);
    let v = r.s.verdicts(&r.server);
    assert_eq!(paths(&v)[v.len() - 3..], ["engine", "engine", "cache"]);
    stop(r.server);
}

#[test]
fn an_engine_that_declines_or_panics_twice_gives_an_internal_error_and_the_server_keeps_serving() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let d = s.file("d.lean", "decline\n");
    let p = s.file("p.lean", "panic\n");
    let k = s.file("k.lean", "die\n");
    let f = s.file("a.lean", "x\n");
    // Each runs once more, isolated, and fails again: no verdict, status 70, the last check's id.
    assert_eq!(s.run(&[&d]), internal_error("the engine declined: scripted (check 2)"));
    assert_eq!(s.run(&[&p]), internal_error("the engine panicked: scripted panic (check 4)"));
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    // A panic that escapes the catch ends the check thread itself; the only thread is replaced.
    assert_eq!(s.run(&[&k]), internal_error("the check's thread died (check 7)"));
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    let g = s.file("g.lean", "y\n");
    assert_eq!(s.run(&[&g]), verdict_of("g.lean", "y\n", 0));
    // Nothing of the failures was cached.
    assert_eq!(s.run(&[&p]), internal_error("the engine panicked: scripted panic (check 10)"));
    assert_eq!((engine.calls.load(SeqCst), engine.isolated_calls.load(SeqCst)), (10, 4));

    let st = status(&server);
    assert_eq!(num(&st, &["counters", "panics"]), 4);
    assert_eq!(num(&st, &["counters", "thread_deaths"]), 2);
    assert_eq!((num(&st, &["counters", "isolated_reruns"]), num(&st, &["counters", "errors"])), (4, 4));
    assert_eq!((num(&st, &["answers", "error"]), num(&st, &["answers", "rerun"])), (4, 0));
    assert_eq!(num(&st, &["workers"]), 1);
    assert_eq!(st.get("healthy").unwrap().as_bool(), Some(true));
    let v = s.verdicts(&server);
    let attempts = ["rerun", "error"];
    let want: Vec<&str> = [&attempts[..], &attempts, &["engine"], &attempts, &["cache", "engine"], &attempts].concat();
    assert_eq!(paths(&v), want);
    assert_eq!(v[0].get("reason").unwrap().as_str(), Some("the engine declined: scripted"));
    assert_eq!(v[1].get("reason").unwrap().as_str(), Some("internal error: the engine declined: scripted (check 2); this file could not be checked"));
    assert_eq!((num(&v[0], &["id"]), num(&v[1], &["id"]), num(&v[1], &["code"])), (1, 2, 70));
    assert!(v[0].get("code").is_none() || v[0].get("code") == Some(&Json::Null));
    assert_eq!(v[1].get("events").unwrap().to_string(), r#"["isolated"]"#);
    assert!(v[3].get("reason").unwrap().as_str().unwrap().contains("scripted panic"));
    assert!(v[6].get("reason").unwrap().as_str().unwrap().contains("thread died"));
    stop(server);
}

#[test]
fn a_check_the_engine_declines_once_is_answered_by_its_isolated_rerun() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    for (name, text, why) in [("d.lean", "flaky\n", "the engine declined: flaky"), ("p.lean", "flakypanic\n", "the engine panicked: scripted panic")] {
        let f = s.file(name, text);
        assert_eq!(s.run(&[&f]), verdict_of(name, text, 0));
        let v = s.verdicts(&server);
        let (attempt, answer) = (&v[v.len() - 2], &v[v.len() - 1]);
        assert_eq!(paths(&v[v.len() - 2..]), ["rerun", "engine"]);
        assert_eq!(attempt.get("reason").unwrap().as_str(), Some(why));
        assert_eq!((num(answer, &["code"]), answer.get("events").unwrap().to_string()), (0, r#"["isolated"]"#.to_string()));
        assert_eq!(num(answer, &["id"]), num(attempt, &["id"]) + 1);
    }
    assert_eq!((engine.calls.load(SeqCst), engine.isolated_calls.load(SeqCst)), (4, 2));
    let st = status(&server);
    assert_eq!((num(&st, &["counters", "isolated_reruns"]), num(&st, &["counters", "errors"])), (2, 0));
    stop(server);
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

#[test]
fn cancel_through_the_kill_api() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("slow.lean", "sleep 60000\n");
    let t0 = Instant::now();
    let child = s.spawn(&[&f]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    let st = status(&server);
    let check = &st.get("checks").unwrap().as_arr().unwrap()[0];
    assert_eq!(check.get("file").unwrap().as_str(), Some("slow.lean"));
    assert!(check.get("age_s").unwrap().as_f64().is_some());
    let id = check.get("id").unwrap().as_u64().unwrap();

    // Over the socket, as `leanfastd cancel ID` does.
    let reply = leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id + 1000)).unwrap();
    assert_eq!(Json::parse(&reply).unwrap().get("cancelled").unwrap().as_bool(), Some(false));
    let reply = leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id)).unwrap();
    assert_eq!(Json::parse(&reply).unwrap().get("cancelled").unwrap().as_bool(), Some(true));

    let out = Ran::from(child.wait_with_output().unwrap());
    assert_eq!(out, killed(130, "killed: cancelled"));
    assert!(t0.elapsed() < Duration::from_secs(20));
    wait_for("the engine to stop", || engine.cancels_seen.load(SeqCst) == 1);
    wait_for("the worker to be free", || num(&status(&server), &["running"]) == 0);
    // A cancelled result is not cached: the same request runs again.
    let child = s.spawn(&[&f]);
    wait_for("the second run", || engine.calls.load(SeqCst) == 2);
    let (id2, _) = running_ids(&server)[0];
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id2)).unwrap();
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(130));
    assert_eq!(paths(&s.verdicts(&server)), ["cancelled", "cancelled"]);
    stop(server);
}

#[test]
fn per_check_timeout() {
    let mut s = Scratch::new();
    s.cfg.timeout_s = 0.3;
    // The same file is to time out twice.
    s.cfg.quarantine_hours = 0.0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("slow.lean", "sleep 60000\n");
    let t0 = Instant::now();
    assert_eq!(s.run(&[&f]), killed(124, "killed: timeout after 0.3 s"));
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(5), "{took:?}");
    wait_for("the engine to stop", || engine.cancels_seen.load(SeqCst) == 1);
    // Quick checks are unaffected, and the timed-out result was not cached.
    let g = s.file("quick.lean", "sleep 20\n");
    assert_eq!(s.run(&[&g]), verdict_of("quick.lean", "sleep 20\n", 0));
    assert_eq!(s.run(&[&f]).code, Some(124));
    assert_eq!(engine.calls.load(SeqCst), 3);
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["timeout", "engine", "timeout"]);
    assert_eq!(num(&status(&server), &["counters", "timeouts"]), 2);
    stop(server);
}

#[test]
fn a_check_that_ignores_cancellation_is_given_up_and_replaced() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    // Long enough for the quick check below to end within it on a loaded machine.
    s.cfg.timeout_s = 1.0;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.max_lost_workers = 1;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("hang.lean", "hang 6000\n");
    let t0 = Instant::now();
    assert_eq!(s.run(&[&f]), killed(124, "killed: timeout after 1 s"));
    assert!(t0.elapsed() < Duration::from_secs(4), "the client is answered at the timeout, not when the engine returns");
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    assert_eq!(engine.kills.load(SeqCst), 1, "Engine::kill is the second rung");
    // The only slot has been replaced: another check runs while the stuck one still sleeps.
    let g = s.file("ok.lean", "x\n");
    assert_eq!(s.run(&[&g]), verdict_of("ok.lean", "x\n", 0));
    assert!(t0.elapsed() < Duration::from_millis(5500), "served while the stuck check was still running");
    let st = status(&server);
    assert_eq!(st.get("healthy").unwrap().as_bool(), Some(true));
    assert!(st.get("checks").unwrap().as_arr().unwrap().iter().any(|c| c.get("state").unwrap().as_str() == Some("lost")));
    // When the stuck call finally returns, its thread ends and is forgotten.
    wait_for("the stuck thread to end", || num(&status(&server), &["lost_threads"]) == 0);
    assert_eq!(num(&status(&server), &["workers"]), 1);
    stop(server);
}

#[test]
fn twenty_concurrent_clients() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let files: Vec<(String, String)> = (0..20)
        .map(|i| {
            let text = format!("sleep 60\n-- file {i}\n");
            (s.file(&format!("f{i}.lean"), &text), text)
        })
        .collect();
    let children: Vec<_> = files.iter().map(|(f, _)| s.spawn(&[f])).collect();
    for (child, (f, text)) in children.into_iter().zip(&files) {
        assert_eq!(Ran::from(child.wait_with_output().unwrap()), verdict_of(f, text, 0));
    }
    assert_eq!(engine.calls.load(SeqCst), 20);
    let max = engine.max_active.load(SeqCst);
    assert!(max <= 4, "admission limit exceeded: {max}");
    assert!(max >= 2, "checks did not overlap: {max}");
    // Again, all at once: twenty cache hits.
    let children: Vec<_> = files.iter().map(|(f, _)| s.spawn(&[f])).collect();
    for (child, (f, text)) in children.into_iter().zip(&files) {
        assert_eq!(Ran::from(child.wait_with_output().unwrap()), verdict_of(f, text, 0));
    }
    assert_eq!(engine.calls.load(SeqCst), 20);
    let v = s.verdicts(&server);
    assert_eq!(v.len(), 40);
    assert_eq!(paths(&v).iter().filter(|p| *p == "cache").count(), 20);
    stop(server);
}

#[test]
fn identical_requests_in_flight_share_one_check() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let text = "sleep 1500\n";
    let f = s.file("same.lean", text);
    let children: Vec<_> = (0..6).map(|_| s.spawn(&[&f])).collect();
    for child in children {
        assert_eq!(Ran::from(child.wait_with_output().unwrap()), verdict_of("same.lean", text, 0));
    }
    // One check for all six. A client that a loaded machine starts after the check has ended is
    // answered from the cache instead of joining it.
    assert_eq!(engine.calls.load(SeqCst), 1);
    let p = paths(&s.verdicts(&server));
    let n = |path: &str| p.iter().filter(|x| *x == path).count();
    assert_eq!((n("engine"), n("shared") + n("cache"), p.len()), (1, 5, 6), "{p:?}");
    assert!(n("shared") >= 1, "{p:?}");
    assert_eq!(num(&status(&server), &["counters", "joined"]), n("shared") as u64);
    stop(server);
}

#[test]
fn fifo_admission() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let mut children = Vec::new();
    for i in 0..5 {
        // The first check runs until it is cancelled below, after the others have arrived.
        let f = s.file(&format!("q{i}.lean"), &format!("sleep {}\n-- {i}\n", if i == 0 { 60000 } else { 20 }));
        children.push(s.spawn(&[&f]));
        // Make the arrival order unambiguous. `requests` counts a request as it is read, before it
        // reaches the scheduler; the scheduler's own figures say it is there.
        wait_for("the request to reach the scheduler", || {
            let st = status(&server);
            num(&st, &["running"]) + num(&st, &["queued"]) == i + 1
        });
    }
    let st = status(&server);
    assert_eq!(num(&st, &["running"]), 1);
    assert_eq!(num(&st, &["queued"]), 4);
    let (first, _) = running_ids(&server)[0].clone();
    // Every queued request waits at least this long behind the first check.
    thread::sleep(Duration::from_millis(200));
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(first)).unwrap();
    let codes: Vec<Option<i32>> = children.into_iter().map(|c| c.wait_with_output().unwrap().status.code()).collect();
    assert_eq!(codes, [Some(130), Some(0), Some(0), Some(0), Some(0)]);
    let v = s.verdicts(&server);
    let order: Vec<&str> = v.iter().map(|x| x.get("file").unwrap().as_str().unwrap()).collect();
    assert_eq!(order, ["q0.lean", "q1.lean", "q2.lean", "q3.lean", "q4.lean"]);
    assert_eq!(engine.max_active.load(SeqCst), 1);
    // Behind the first check, each waited for the one check thread and for nothing else.
    for x in &v[1..] {
        let queue = x.get("queue_ms").unwrap().as_f64().unwrap();
        assert!(queue > 100.0, "{x}");
        assert_eq!(members(x.get("hold_ms").unwrap()), ["slot"], "{x}");
        assert!((parts_sum(x.get("hold_ms").unwrap()) - queue).abs() < 0.05, "{x}");
    }
    stop(server);
}

#[test]
fn a_client_that_leaves_cancels_its_check() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("slow.lean", "sleep 60000\n");
    let mut child = s.spawn(&[&f]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("the engine to be cancelled", || engine.cancels_seen.load(SeqCst) == 1);
    wait_for("the worker to be free", || num(&status(&server), &["running"]) == 0);
    assert_eq!(num(&status(&server), &["counters", "clients_gone"]), 1);

    // With two clients on one check, the check survives the first one leaving. It runs long enough
    // for the second client to join and the first one's departure to be seen on a loaded machine.
    let g = s.file("shared.lean", "sleep 4000\n");
    let mut first = s.spawn(&[&g]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    let second = s.spawn(&[&g]);
    wait_for("the second client to join", || num(&status(&server), &["counters", "joined"]) == 1);
    first.kill().unwrap();
    first.wait().unwrap();
    wait_for("both departures to be seen", || num(&status(&server), &["counters", "clients_gone"]) == 2);
    assert_eq!((running_ids(&server).len(), engine.cancels_seen.load(SeqCst)), (1, 1));
    assert_eq!(Ran::from(second.wait_with_output().unwrap()), verdict_of("shared.lean", "sleep 4000\n", 0));
    // Each request that got no answer is in the log too.
    let v = s.verdicts(&server);
    let mut p = paths(&v);
    p.sort();
    assert_eq!(p, ["abandoned", "abandoned", "engine"]);
    assert!(v.iter().all(|x| x.get("key").unwrap().as_str().is_some()));
    stop(server);
}

fn running_files(server: &leanfastd::Server) -> Vec<String> {
    running_ids(server).into_iter().map(|c| c.1).collect()
}

/// A server whose memory footprint is whatever the test says.
fn with_fake_footprint(s: &Scratch, engine: Arc<FakeEngine>, opts: ServerOptions) -> (leanfastd::Server, Arc<AtomicU64>) {
    let footprint = Arc::new(AtomicU64::new(10));
    let fp = footprint.clone();
    let opts = ServerOptions { footprint: Arc::new(move || Some(fp.load(SeqCst))), ..opts };
    (s.start_with(engine, opts), footprint)
}

/// A server whose footprint is a base the test sets plus what the scripted checks' threads hold
/// (`own=N`), as a real process's would be.
fn with_base_footprint(s: &Scratch, engine: Arc<FakeEngine>) -> (leanfastd::Server, Arc<AtomicU64>) {
    let base = Arc::new(AtomicU64::new(10));
    let (b, e) = (base.clone(), engine.clone());
    let opts = counting_threads(&engine, ServerOptions::default());
    let opts = ServerOptions { footprint: Arc::new(move || Some(b.load(SeqCst) + e.own_total())), ..opts };
    (s.start_with(engine, opts), base)
}

/// Sets the footprint and waits until the scheduler has sampled it.
fn set_footprint(server: &leanfastd::Server, footprint: &AtomicU64, bytes: u64) {
    footprint.store(bytes, SeqCst);
    wait_for("the footprint to be sampled", || num(&status(server), &["memory", "footprint_bytes"]) == bytes);
}

/// What `leanfast FILE` printed when the engine answered with exit code 0.
fn answered(name: &str, contents: &str) -> Ran {
    verdict_of(name, contents, 0)
}

fn wait_out(child: std::process::Child) -> Ran {
    Ran::from(child.wait_with_output().unwrap())
}

#[test]
fn profile_command_without_the_profiler_says_so_and_writes_nothing() {
    let s = Scratch::new();
    let server = s.start(Arc::new(FakeEngine::default()));
    let out = s.dir.join("prof");
    let err = leanfastd::control::text(&s.cfg.socket, &Request::Profile(out.to_string_lossy().into_owned())).unwrap_err();
    assert!(err.to_string().contains("the profiler is off"), "{err}");
    assert!(!out.exists());
    stop(server);
}

#[test]
fn shed_command_cancels_the_newest_check() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let mut children = Vec::new();
    for i in 0..3 {
        let f = s.file(&format!("m{i}.lean"), &format!("sleep 60000\n-- {i}\n"));
        children.push(s.spawn(&[&f]));
        wait_for("the check to start", || running_ids(&server).len() == i + 1);
    }
    let reply = leanfastd::control::text(&s.cfg.socket, &Request::Shed).unwrap();
    assert_eq!(Json::parse(&reply).unwrap().get("shed").unwrap().as_u64(), Some(3));
    let last = children.pop().unwrap();
    assert_eq!(Ran::from(last.wait_with_output().unwrap()), killed(137, "killed: shed"));
    assert_eq!(running_files(&server), ["m0.lean", "m1.lean"]);
    stop(server);
    for c in children {
        c.wait_with_output().unwrap();
    }
}

#[test]
fn without_the_escalation_the_soft_limit_holds_admission_and_the_hard_limit_cancels() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_soft_bytes = 1000;
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 1000;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let c = s.file("c.lean", "sleep 300\n-- c\n");
    let first = s.spawn(&[&a]);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);
    let second = s.spawn(&[&b]);
    wait_for("b to start", || running_files(&server) == ["a.lean", "b.lean"]);

    // Above the soft limit nothing new starts, and nothing is cancelled.
    set_footprint(&server, &footprint, 1500);
    let third = s.spawn(&[&c]);
    wait_for("c to queue", || num(&status(&server), &["queued"]) == 1);
    thread::sleep(Duration::from_millis(150));
    let st = status(&server);
    assert_eq!(st.get("admission").unwrap().as_str(), Some("memory"));
    assert_eq!(num(&st, &["queued"]), 1);
    assert_eq!(num(&st, &["memory", "soft_bytes"]), 1000);
    assert_eq!(num(&st, &["memory", "hard_bytes"]), 2000);
    assert_eq!(running_files(&server), ["a.lean", "b.lean"]);
    assert!(engine.releases.load(SeqCst) >= 1, "the engine was asked to give memory back");

    // Above the hard limit the check running longest goes first, the next one a cool-down later.
    footprint.store(5000, SeqCst);
    assert_eq!(Ran::from(first.wait_with_output().unwrap()), killed(137, "killed: memory limit"));
    assert_eq!(Ran::from(second.wait_with_output().unwrap()), killed(137, "killed: memory limit"));
    assert_eq!(engine.calls.load(SeqCst), 2, "nothing starts above the hard limit");

    // Back under the soft limit the queued check runs.
    footprint.store(10, SeqCst);
    assert_eq!(Ran::from(third.wait_with_output().unwrap()), verdict_of("c.lean", "sleep 300\n-- c\n", 0));
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "sheds"]), 2);
    assert_eq!(st.get("admission").unwrap().as_str(), Some("open"));
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["memory", "memory", "engine"]);
    assert_eq!(v[0].get("file").unwrap().as_str(), Some("a.lean"));
    assert_eq!(v[0].get("code").unwrap().as_i64(), Some(137));
    // The cool-down between the two by when the scheduler cancelled each (the request's start plus
    // its time before the queue, in it and running): a client, or the request thread, may see the answer late.
    let shed = |j: &Json| {
        let f = |k: &str| j.get(k).unwrap().as_f64().unwrap();
        let pre: f64 = j.get("pre_ms").unwrap().members().iter().map(|(_, v)| v.as_f64().unwrap()).sum();
        f("ts") - f("ms") + pre + f("queue_ms") + f("run_ms")
    };
    assert!(shed(&v[1]) - shed(&v[0]) >= 950.0, "{} then {}", v[0], v[1]);
    stop(server);
}

#[test]
fn above_the_hard_limit_with_nothing_to_cancel_requests_wait() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.concurrency = 1;
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 300;
    s.cfg.cancel_grace_s = 0.6;
    s.cfg.memory_idle_exit_s = 0.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "x\n");
    let running = s.spawn(&[&a]);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);
    let queued = s.spawn(&[&b]);
    wait_for("b to queue", || num(&status(&server), &["queued"]) == 1);

    // The running check is cancelled; the memory does not come back. Starting the queued check would
    // only get it cancelled as well, so it waits: it is not killed.
    footprint.store(5000, SeqCst);
    assert_eq!(Ran::from(running.wait_with_output().unwrap()), killed(137, "killed: memory limit"));
    // A state that lasts is one only a restart cures: `status` says so.
    wait_for("the server to call itself unhealthy", || status(&server).get("healthy").unwrap().as_bool() == Some(false));
    let st = status(&server);
    assert_eq!((st.get("admission").unwrap().as_str(), num(&st, &["queued"])), (Some("memory"), 1));
    assert_eq!(engine.calls.load(SeqCst), 1);
    assert!(engine.releases.load(SeqCst) >= 1);
    assert_eq!(s.left.load(SeqCst), 0, "memory_idle_exit_s 0: no restart");

    // The memory comes back: service resumes.
    set_footprint(&server, &footprint, 10);
    assert_eq!(Ran::from(queued.wait_with_output().unwrap()), verdict_of("b.lean", "x\n", 0));
    let st = status(&server);
    assert_eq!(st.get("healthy").unwrap().as_bool(), Some(true));
    assert!(st.get("memory").unwrap().get("idle_over_limit_s").unwrap().as_f64().is_none());
    assert_eq!(paths(&s.verdicts(&server)), ["memory", "engine"]);
    assert_eq!((num(&st, &["answers", "memory"]), num(&st, &["answers", "error"])), (1, 0));
    stop(server);
}

#[test]
fn memory_held_with_nothing_running_ends_in_a_restart_and_clients_go_to_the_next_server() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    // Long enough for a loaded machine to start the client below before the server leaves.
    s.cfg.memory_idle_exit_s = 3.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let b = s.file("b.lean", "x\n");
    assert_eq!(s.run(&[&b]), answered("b.lean", "x\n"));
    footprint.store(5000, SeqCst);
    wait_for("admission to close", || status(&server).get("admission").and_then(Json::as_str) == Some("memory"));
    // A request that arrives now waits, is told to come again when the server leaves, and is answered
    // by the next server: nothing killed.
    let c = s.file("c.lean", "y\n");
    let waiting = s.patient_client(10_000).arg(&c).spawn().unwrap();
    wait_for("c to queue", || status(&server).get("queued").and_then(Json::as_u64) == Some(1));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert_eq!((files_with(&v, "engine"), files_with(&v, "retry")), (vec!["b.lean".to_string()], vec!["c.lean".to_string()]), "{v:?}");
    assert!(paths(&v).iter().all(|p| p == "engine" || p == "retry"), "{v:?}");
    assert!(!s.cfg.socket.exists());
    // Whoever arrives between the two servers finds the sign and waits as well.
    let d = s.file("d.lean", "z\n");
    let arriving = s.patient_client(10_000).arg(&d).spawn().unwrap();
    thread::sleep(Duration::from_millis(300));
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    assert_eq!(wait_out(waiting), answered("c.lean", "y\n"));
    assert_eq!(wait_out(arriving), answered("d.lean", "z\n"));
    assert_eq!(engine.calls.load(SeqCst), 1);
    assert_eq!(num(&status(&next), &["answers", "engine"]), 2);
    stop(next);
}

#[test]
fn leaving_for_memory_sends_running_and_queued_checks_to_the_next_server() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.memory_abort_bytes = 4000;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    // a runs long enough for b to be seen queued behind it on a loaded machine.
    let a = s.file("a.lean", "hang 3000\n-- a\n");
    let b = s.file("b.lean", "x\n");
    let running = s.patient_client(10_000).arg(&a).spawn().unwrap();
    wait_for("a to start", || running_files(&server) == ["a.lean"]);
    let queued = s.patient_client(10_000).arg(&b).spawn().unwrap();
    wait_for("b to queue", || num(&status(&server), &["queued"]) == 1);
    footprint.store(5000 + PAST_ABORT_MARGIN, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    // While the old server is on its way out it answers "retry" to whoever asks; the clients keep
    // waiting for its successor.
    server.join();
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    assert_eq!(wait_out(running), answered("a.lean", "hang 3000\n-- a\n"));
    assert_eq!(wait_out(queued), answered("b.lean", "x\n"));
    let st = status(&next);
    assert_eq!((num(&st, &["answers", "engine"]), num(&st, &["answers", "error"])), (2, 0));
    stop(next);
}

/// The escalation with short waits: soft limit 1000, hard limit 3000.
fn escalating(s: &mut Scratch) {
    // the drain of the earlier escalation; `lanes` for the default
    s.cfg.memory_soft_drain = true;
    s.cfg.memory_soft_bytes = 1000;
    s.cfg.memory_hard_bytes = 3000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.memory_drain_s = 5.0;
    s.cfg.memory_idle_exit_s = 0.3;
}

/// The files of the verdict lines with this path, each once. A client that sends its request again
/// before a leaving server has closed its socket (a loaded machine) is told "retry" again: more
/// lines, nothing lost.
fn files_with(v: &[Json], path: &str) -> Vec<String> {
    let mut f: Vec<String> = v.iter().filter(|l| l.get("path").and_then(Json::as_str) == Some(path)).filter_map(|l| Some(l.get("file")?.as_str()?.to_string())).collect();
    f.sort();
    f.dedup();
    f
}

fn admission(server: &leanfastd::Server) -> String {
    status(server).get("admission").unwrap().as_str().unwrap().to_string()
}

/// Starts `files` one after the other, each as the next running check, after those running already.
fn start_in_order(s: &Scratch, server: &leanfastd::Server, files: &[&str], patient: bool) -> Vec<std::process::Child> {
    let mut out = Vec::new();
    let before = running_ids(server).len();
    for (i, f) in files.iter().enumerate() {
        out.push(if patient { s.patient_client(10_000).arg(f).spawn().unwrap() } else { s.spawn(&[f]) });
        wait_for("the check to start", || running_ids(server).len() == before + i + 1);
    }
    out
}

/// Over the soft limit with no check over its own limit nothing is stopped on a guess: the engine is
/// asked to give memory back, and when it comes back within the wait everything goes on.
#[test]
fn above_the_soft_limit_no_check_is_stopped_and_that_is_all_when_the_memory_comes_back() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_release_wait_s = 600.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let c = s.file("c.lean", "x\n");
    let running = start_in_order(&s, &server, &[&a, &b], false);
    set_footprint(&server, &footprint, 1500);
    let third = s.spawn(&[&c]);
    wait_for("c to queue", || num(&status(&server), &["queued"]) == 1);
    assert_eq!(admission(&server), "memory");
    wait_for("the engine to be asked for memory back", || engine.releases.load(SeqCst) >= 1);
    thread::sleep(Duration::from_millis(200));
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "sheds"]), num(&st, &["memory", "retries"]), num(&st, &["memory", "check_limit_cancels"])), (0, 0, 0));
    assert_eq!(running_files(&server), ["a.lean", "b.lean"]);
    // The memory comes back: the queue moves, nobody leaves.
    footprint.store(500, SeqCst);
    assert_eq!(wait_out(third), answered("c.lean", "x\n"));
    let st = status(&server);
    assert_eq!(st.get("admission").unwrap().as_str(), Some("open"));
    assert!(st.get("memory").unwrap().get("over_limit_s").unwrap().as_f64().is_none());
    assert_eq!((running_files(&server), s.left.load(SeqCst)), (vec!["a.lean".to_string(), "b.lean".to_string()], 0));
    // A server that shuts down tells its clients to send their requests again; these do not wait.
    stop(server);
    for c in running {
        assert_eq!(wait_out(c), s.no_server(0));
    }
    let mut p = paths(&s.verdicts_on_disk());
    p.sort();
    assert_eq!(p, ["engine", "retry", "retry"]);
}

/// The engine's figure for a check counts what grew beside it: a check over the per-check limit by
/// that figure alone is not evidence. Over the soft limit the server releases, drains and leaves; what
/// was in flight is answered by the next server.
#[test]
fn above_the_soft_limit_without_evidence_the_server_drains_and_the_next_server_answers() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_drain_s = 0.5;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let a_text = format!("sleep 60000 mem={} own={}\n", 2000 * MB, 100 * MB);
    let b_text = format!("sleep 60000 mem={} own={}\n", 500 * MB, 400 * MB);
    let (a, b) = (s.file("a.lean", &a_text), s.file("b.lean", &b_text));
    let running = start_in_order(&s, &server, &[&a, &b], true);
    wait_for("both figures", || engine.memory_reports() == 2);
    footprint.store(1500, SeqCst);
    wait_for("the drain", || admission(&server) == "draining");
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "sheds"]), num(&st, &["memory", "check_limit_cancels"])), (0, 0));
    assert!(engine.releases.load(SeqCst) >= 1);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert!(paths(&v).iter().all(|p| p == "retry"), "{v:?}");
    assert_eq!(files_with(&v, "retry"), ["a.lean", "b.lean"], "{v:?}");
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    let out: Vec<Ran> = running.into_iter().map(wait_out).collect();
    assert_eq!(out, [answered("a.lean", &a_text), answered("b.lean", &b_text)]);
    assert_eq!(num(&status(&next), &["answers", "engine"]), 2);
    stop(next);
}

/// Where the host does not count memory by thread for every thread (macOS, or the pool hook not
/// installed), the per-check limit does nothing: even a check whose figures are both far over it runs
/// on, and the process limits decide.
#[test]
fn without_figures_by_thread_the_per_check_limit_does_not_act_and_the_process_limits_do() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_drain_s = 0.5;
    let engine = Arc::new(FakeEngine::default());
    engine.threads_hidden.store(true, SeqCst);
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let big_text = format!("sleep 60000 mem={} own={}\n", 5000 * MB, 5000 * MB);
    let small_text = format!("sleep 60000 mem={} own={}\n", 100 * MB, 100 * MB);
    let (big, small) = (s.file("big.lean", &big_text), s.file("small.lean", &small_text));
    let running = start_in_order(&s, &server, &[&big, &small], true);
    wait_for("both figures", || engine.memory_reports() == 2);
    thread::sleep(Duration::from_millis(200));
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "check_limit_cancels"]), 0);
    let checks = st.get("checks").unwrap().as_arr().unwrap();
    assert!(checks.iter().all(|c| c.get("mem_thread_bytes").is_none() && c.get("mem_bytes").is_some()), "{st}");
    assert_eq!(running_files(&server), ["big.lean", "small.lean"]);
    // Over the soft limit: no victim is guessed, the server drains and leaves.
    footprint.store(1500, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    // Each client was told "retry" at least once. A client that sends its request again before the
    // leaving server has closed its socket (a loaded machine) is told "retry" again by the same
    // server: more lines, nothing lost.
    let v = s.verdicts_on_disk();
    assert!(paths(&v).iter().all(|p| p == "retry"), "{v:?}");
    let mut files: Vec<&str> = v.iter().filter_map(|l| l.get("file").and_then(Json::as_str)).collect();
    files.sort();
    files.dedup();
    assert_eq!(files, ["big.lean", "small.lean"], "{v:?}");
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    let out: Vec<Ran> = running.into_iter().map(wait_out).collect();
    assert_eq!(out, [answered("big.lean", &big_text), answered("small.lean", &small_text)]);
    stop(next);
}

#[test]
fn memory_that_stays_ends_in_a_drain_and_a_restart_and_no_check_is_lost() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_drain_s = 4.0;
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 2500\n-- b\n");
    let c = s.file("c.lean", "x\n");
    // The client of a waits only 2 s for a server that does not answer, less than its check takes in
    // all: time in which the server worked on it (heartbeats) does not count.
    let stopped = s.patient_client(2_000).arg(&a).spawn().unwrap();
    wait_for("a to start", || running_ids(&server).len() == 1);
    let mut running = start_in_order(&s, &server, &[&b], true);
    running.insert(0, stopped);
    set_footprint(&server, &footprint, 1500);
    let queued = s.patient_client(10_000).arg(&c).spawn().unwrap();
    wait_for("c to queue", || num(&status(&server), &["queued"]) == 1);
    // The memory does not come back: nothing new starts, nothing is stopped, the check that ends in
    // time is answered by this server; at the drain's end the rest goes to the next server. On a
    // loaded machine b may have ended by now, so only what the drain guarantees is asserted.
    wait_for("the drain", || admission(&server) == "draining");
    let st = status(&server);
    let state_of = |file: &str| {
        let checks = st.get("checks").unwrap().as_arr().unwrap();
        checks.iter().find(|c| c.get("file").and_then(Json::as_str) == Some(file)).and_then(|c| c.get("state")?.as_str().map(str::to_string))
    };
    assert_eq!((state_of("a.lean").as_deref(), state_of("c.lean").as_deref()), (Some("running"), Some("queued")), "{st}");
    assert_eq!((num(&st, &["queued"]), num(&st, &["memory", "sheds"])), (1, 0), "{st}");
    assert_eq!(wait_out(running.remove(1)), answered("b.lean", "sleep 2500\n-- b\n"));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    // b answered by the engine; a and c told "retry", again each time a client sent its request
    // before the leaving server closed its socket (a loaded machine): more lines, nothing lost.
    let v = s.verdicts_on_disk();
    let of = |path: &str| {
        let mut f: Vec<&str> = v.iter().filter(|l| l.get("path").and_then(Json::as_str) == Some(path)).filter_map(|l| l.get("file")?.as_str()).collect();
        f.sort();
        f.dedup();
        f
    };
    assert_eq!((of("engine"), of("retry")), (vec!["b.lean"], vec!["a.lean", "c.lean"]), "{v:?}");
    assert_eq!(paths(&v).iter().filter(|p| *p == "engine").count(), 1, "{v:?}");
    assert!(paths(&v).iter().all(|p| p == "engine" || p == "retry"), "{v:?}");
    // The next server answers the queued request and the one that still ran, which takes no time there.
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    assert_eq!(wait_out(queued), answered("c.lean", "x\n"));
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", "sleep 60000\n-- a\n"));
    stop(next);
}

#[test]
fn a_drain_ends_at_its_deadline_and_what_still_runs_goes_to_the_next_server() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_drain_s = 0.4;
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 3000\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a, &b], true);
    footprint.store(1500, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    let v = s.verdicts_on_disk();
    assert!(paths(&v).iter().all(|p| p == "retry"), "{v:?}");
    assert_eq!(files_with(&v, "retry"), ["a.lean", "b.lean"], "{v:?}");
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", "sleep 60000\n-- a\n"));
    assert_eq!(wait_out(running.remove(0)), answered("b.lean", "sleep 3000\n-- b\n"));
    stop(next);
}

#[test]
fn a_cancelled_check_that_does_not_stop_is_killed_and_the_server_leaves() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.cancel_grace_s = 0.3;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let a = s.file("a.lean", "hang 3000\n");
    let running = s.spawn(&[&a]);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);
    footprint.store(5000, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!((s.left.load(SeqCst), engine.kills.load(SeqCst)), (75, 1));
    server.join();
    // Its run again would have been in the next server; this client does not wait for one.
    assert_eq!(wait_out(running), s.no_server(0));
    assert_eq!(paths(&s.verdicts_on_disk()), ["memory_retry", "retry"]);
}

#[test]
fn at_the_hard_limit_a_check_goes_at_once_and_the_server_drains() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_release_wait_s = 600.0;
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 1500\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a, &b], false);
    footprint.store(5000, SeqCst);
    wait_for("a to be stopped", || checks_by_state(&server, "held") == ["a.lean"]);
    assert_eq!(admission(&server), "draining");
    assert_eq!(wait_out(running.remove(1)), answered("b.lean", "sleep 1500\n-- b\n"));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    assert_eq!(wait_out(running.remove(0)), s.no_server(0));
    assert_eq!(paths(&s.verdicts_on_disk()), ["memory_retry", "retry", "engine"]);
}

#[test]
fn without_cancelling_at_the_soft_limit_the_server_drains_and_nobody_is_killed() {
    let mut s = Scratch::new();
    escalating(&mut s);
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let a = s.file("a.lean", "sleep 1500\n-- a\n");
    let b = s.file("b.lean", "sleep 1500\n-- b\n");
    let running = start_in_order(&s, &server, &[&a, &b], false);
    footprint.store(1500, SeqCst);
    wait_for("the drain", || admission(&server) == "draining");
    let out: Vec<Ran> = running.into_iter().map(wait_out).collect();
    assert_eq!(out, [answered("a.lean", "sleep 1500\n-- a\n"), answered("b.lean", "sleep 1500\n-- b\n")]);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    assert_eq!(paths(&s.verdicts_on_disk()), ["engine", "engine"]);
}

#[test]
fn a_drain_is_called_off_when_the_memory_comes_back() {
    let mut s = Scratch::new();
    escalating(&mut s);
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let c = s.file("c.lean", "x\n");
    let running = start_in_order(&s, &server, &[&a], false);
    footprint.store(1500, SeqCst);
    wait_for("the drain", || admission(&server) == "draining");
    footprint.store(500, SeqCst);
    wait_for("admission to open", || admission(&server) == "open");
    assert_eq!(s.run(&[&c]), answered("c.lean", "x\n"));
    let st = status(&server);
    assert!(st.get("memory").unwrap().get("draining_s").unwrap().as_f64().is_none());
    assert_eq!((running_files(&server), s.left.load(SeqCst)), (vec!["a.lean".to_string()], 0));
    stop(server);
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

/// Over the soft limit with nothing running, the server leaves for a fresh process, but never while
/// requests wait (rc9e test_teardown: the requeued run of a check waited behind a given-up check's
/// memory, the server left, the next took the request from the spool and met the same, a loop): under
/// the hard limit a waiting request runs in this server, one at a time; with none waiting it leaves.
#[test]
fn above_the_soft_limit_with_nothing_running_a_waiting_request_runs_and_then_the_server_leaves() {
    let mut s = Scratch::new();
    escalating(&mut s);
    // the default escalation (no drain at the soft limit)
    s.cfg.memory_soft_drain = false;
    s.cfg.memory_idle_exit_s = 1.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    set_footprint(&server, &footprint, 1500);
    let c = s.file("c.lean", "sleep 1500\n");
    let d = s.file("d.lean", "y\n");
    let first = s.patient_client(10_000).arg(&c).spawn().unwrap();
    wait_for("c to run", || running_files(&server) == ["c.lean"]);
    // one at a time: d waits while c runs, then runs; the server stays meanwhile
    let second = s.patient_client(10_000).arg(&d).spawn().unwrap();
    wait_for("d to queue", || status(&server).get("queued").and_then(Json::as_u64) == Some(1));
    assert_eq!(running_files(&server), ["c.lean"]);
    assert_eq!(wait_out(first), answered("c.lean", "sleep 1500\n"));
    assert_eq!(wait_out(second), answered("d.lean", "y\n"));
    assert_eq!(s.left.load(SeqCst), 0);
    // nothing waits any more: it leaves
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    let v = s.verdicts_on_disk();
    assert!(files_with(&v, "retry").is_empty(), "{v:?}");
    assert_eq!(engine.calls.load(SeqCst), 2);
}

/// rc9e test_teardown, the loop: a request stopped for memory waited for its next run when the server
/// left for memory; the next took it from the spool and the same happened again. A request waiting
/// (held for another run, or a memory suspect not yet started) at `MEMORY_KILL_STRIKES` memory exits is
/// answered "killed" for memory once, and its strikes are cleared: the next request with its bytes runs.
#[test]
fn a_request_waiting_at_three_memory_exits_is_answered_killed_once_instead_of_a_restart_loop() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_soft_drain = false;
    s.cfg.concurrency = 2;
    // long enough for the client to send its request again to the next server before it leaves
    s.cfg.memory_idle_exit_s = 2.0;
    let x = s.file("x.lean", "sleep 60000\n-- x\n");
    let start = |fp: u64| {
        let footprint = Arc::new(AtomicU64::new(fp));
        let f = footprint.clone();
        let opts = ServerOptions { footprint: Arc::new(move || Some(f.load(SeqCst))), ..ServerOptions::default() };
        (s.start_with(Arc::new(FakeEngine::default()), opts), footprint)
    };
    let client = s.patient_client(120_000).arg(&x).spawn().unwrap();
    // 1: x runs, is stopped for memory over the hard limit and requeued; nothing runs, the server
    // leaves for memory with x waiting for its next run
    let (server, footprint) = start(10);
    wait_for("x to run", || running_files(&server) == ["x.lean"]);
    footprint.store(5000, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    s.left.store(0, SeqCst);
    // 2, 3: the next servers hold the same memory (over the hard limit): x, a memory suspect, cannot
    // start, and they leave for memory with it waiting
    for round in 2..=3 {
        let (server, _footprint) = start(5000);
        wait_for(&format!("x to wait in server {round}"), || status(&server).get("queued").and_then(Json::as_u64) == Some(1));
        wait_for("the server to leave", || s.left.load(SeqCst) != 0);
        server.join();
        s.left.store(0, SeqCst);
    }
    // 4: answered "killed" for memory, once, without a run
    let (last, _footprint) = start(10);
    let out = wait_out(client);
    assert_eq!((out.code, out.stdout.as_str()), (Some(137), ""), "{out:?}");
    assert!(out.stderr.starts_with("leanfast: killed: memory") && out.stderr.contains("3 memory exits"), "{out:?}");
    assert!(running_files(&last).is_empty());
    // its strikes are cleared: the next request with its bytes runs as usual
    let again = s.patient_client(10_000).arg(&x).spawn().unwrap();
    wait_for("x to run again", || running_files(&last) == ["x.lean"]);
    drop(again);
    stop(last);
}

/// A server whose allocator gives memory back on request (`ServerOptions::give_back`): a trim brings
/// the footprint down to `to` while `gives` is set, and returns what it took off.
fn with_give_back(s: &Scratch, engine: Arc<FakeEngine>, to: u64) -> (leanfastd::Server, Arc<AtomicU64>, Arc<std::sync::atomic::AtomicBool>) {
    let footprint = Arc::new(AtomicU64::new(10));
    let gives = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (fp, f2, g) = (footprint.clone(), footprint.clone(), gives.clone());
    let give_back = leanfastd::GiveBack {
        trim: Arc::new(move || if g.load(SeqCst) { f2.swap(to, SeqCst).saturating_sub(to) } else { 0 }),
        stats: Arc::new(|| Some(Json::obj().with("committed_bytes", 7u64 << 20).with("free_bytes", 1u64 << 20))),
    };
    let opts = ServerOptions { footprint: Arc::new(move || Some(fp.load(SeqCst))), give_back: Some(give_back), ..ServerOptions::default() };
    (s.start_with(engine, opts), footprint, gives)
}

fn trims(server: &leanfastd::Server) -> (u64, String) {
    let st = status(server);
    let a = st.get("memory").and_then(|m| m.get("allocator")).cloned().unwrap();
    let why = a.get("last_trim").and_then(|t| t.get("why")).and_then(Json::as_str).unwrap_or("").to_string();
    (a.get("trims").and_then(Json::as_u64).unwrap(), why)
}

#[test]
fn the_allocator_gives_memory_back_before_admission_is_held_and_when_the_server_goes_idle() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_idle_restart_bytes = 600;
    s.cfg.memory_idle_exit_s = 1.5;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint, gives) = with_give_back(&s, engine.clone(), 10);
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "allocator", "stats", "committed_bytes"]), 7 << 20);
    assert_eq!(trims(&server).0, 0);
    // Over the soft limit with a check running: the trim comes first and brings the footprint back,
    // so admission is not held and the check beside it starts.
    let a = s.file("a.lean", "sleep 3000\n");
    let mut running = start_in_order(&s, &server, &[&a], false);
    footprint.store(2000, SeqCst);
    wait_for("a trim", || trims(&server).0 == 1);
    assert!(trims(&server).1.starts_with("footprint 0 MB is over the soft limit of 0 MB"), "{:?}", trims(&server));
    assert_eq!(num(&status(&server), &["memory", "allocator", "last_trim", "bytes"]), 1990);
    let b = s.file("b.lean", "x\n");
    assert_eq!(s.run(&[&b]), answered("b.lean", "x\n"));
    assert_eq!(admission(&server), "open");
    assert_eq!(status(&server).get("memory").and_then(|m| m.get("over_limit_s")), Some(&Json::Null));
    // The server goes idle: one trim more.
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", "sleep 3000\n"));
    wait_for("the idle trim", || trims(&server) == (2, "no check runs any more".to_string()));
    // Memory left behind over the idle limit: given back before the server would leave for it, so it
    // stays; when nothing comes back, it leaves as before.
    footprint.store(800, SeqCst);
    wait_for("the trim before leaving", || trims(&server).0 == 3);
    assert!(trims(&server).1.starts_with("footprint 0 MB is over the idle limit of 0 MB"), "{:?}", trims(&server));
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(s.left.load(SeqCst), 0);
    gives.store(false, SeqCst);
    footprint.store(800, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    assert_eq!(engine.calls.load(SeqCst), 2);
}

#[test]
fn memory_left_behind_is_shed_when_nothing_runs_and_no_check_is_lost() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_idle_restart_bytes = 600;
    // Long enough for a loaded machine to start the client below before the server leaves.
    s.cfg.memory_idle_exit_s = 3.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    assert_eq!(status(&server).get("restarts"), Some(&Json::obj()));
    // Above the idle limit and under the soft limit: while a check runs, others start as ever. It runs
    // long beside what a loaded machine takes to start the client of b.
    let a = s.file("a.lean", "sleep 8000\n");
    let mut running = start_in_order(&s, &server, &[&a], false);
    set_footprint(&server, &footprint, 800);
    let b = s.file("b.lean", "x\n");
    assert_eq!(s.run(&[&b]), answered("b.lean", "x\n"));
    thread::sleep(Duration::from_millis(500));
    assert_eq!((admission(&server), s.left.load(SeqCst)), ("open".to_string(), 0));
    // The check ends and nothing runs: the next request waits, the server leaves, the next one answers.
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", "sleep 8000\n"));
    wait_for("admission to close", || admission(&server) == "memory");
    let c = s.file("c.lean", "y\n");
    let waiting = s.patient_client(10_000).arg(&c).spawn().unwrap();
    wait_for("c to queue", || status(&server).get("queued").and_then(Json::as_u64) == Some(1));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert_eq!((files_with(&v, "engine"), files_with(&v, "retry")), (vec!["a.lean".to_string(), "b.lean".to_string()], vec!["c.lean".to_string()]), "{v:?}");
    assert_eq!(paths(&v).iter().filter(|p| *p == "engine").count(), 2, "{v:?}");
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    assert_eq!(wait_out(waiting), answered("c.lean", "y\n"));
    assert_eq!(engine.calls.load(SeqCst), 2);
    // The next server says why the one before it left.
    let st = status(&next);
    assert_eq!(num(&st, &["restarts", "count", "idle_memory"]), 1);
    let why = st.get("restarts").and_then(|r| r.get("last")).and_then(|l| l.get("why")).and_then(Json::as_str).unwrap().to_string();
    assert!(why.starts_with("footprint 0 MB is over the idle limit of 0 MB and no check has been running for "), "{why}");
    stop(next);
}

#[test]
fn above_the_idle_limit_requests_wait_and_go_on_when_the_memory_is_back() {
    let mut s = Scratch::new();
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_idle_restart_bytes = 600;
    s.cfg.memory_idle_exit_s = 30.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    // A server that has not run a check holds nothing a fresh one would not hold: it goes on.
    set_footprint(&server, &footprint, 800);
    assert_eq!(admission(&server), "open");
    let b = s.file("b.lean", "x\n");
    assert_eq!(s.run(&[&b]), answered("b.lean", "x\n"));
    // What a check has just given back may not show in the footprint yet: nothing starts, and when the
    // memory is back within the time, the server stays.
    assert_eq!(admission(&server), "memory");
    let c = s.file("c.lean", "y\n");
    let waiting = s.spawn(&[&c]);
    wait_for("the request to queue", || num(&status(&server), &["queued"]) == 1);
    footprint.store(100, SeqCst);
    assert_eq!(wait_out(waiting), answered("c.lean", "y\n"));
    assert_eq!((admission(&server), s.left.load(SeqCst), engine.calls.load(SeqCst)), ("open".to_string(), 0, 2));
    stop(server);
}

#[test]
fn a_memory_victim_at_the_hard_limit_is_answered_killed_when_configured() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_answer = MemoryAnswer::Killed;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000 mem=100\n");
    let b = s.file("b.lean", "sleep 60000 mem=900\n");
    let mut running = start_in_order(&s, &server, &[&a, &b], false);
    wait_for("the engine to report memory for both checks", || engine.memory_reports() == 2);
    footprint.store(5000, SeqCst);
    // Without figures by thread the engine's figure decides: the larger one goes, not the one running
    // longest.
    assert_eq!(wait_out(running.remove(1)), killed(137, "killed: memory limit"));
    assert_eq!(running_files(&server), ["a.lean"]);
    footprint.store(500, SeqCst);
    stop(server);
    assert_eq!(wait_out(running.remove(0)), s.no_server(0));
    // In order of arrival: a.lean ended with the server, b.lean was the victim.
    let v = s.verdicts_on_disk();
    assert_eq!(paths(&v), ["retry", "memory"]);
    assert_eq!(v[1].get("events").unwrap().to_string(), r#"["quarantined","memory_victim","memory_killed","server_killed"]"#);
}

#[test]
fn a_request_that_was_in_flight_when_two_servers_left_is_answered_by_the_third() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_drain_s = 0.3;
    let a = s.file("a.lean", "sleep 60000\n");
    // The first server leaves at the end of a drain while the check runs; so does the second, to
    // which the client sent the request again. Each said so ("retry"): the client goes on waiting.
    let (first, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let client = s.patient_client(10_000).arg(&a).spawn().unwrap();
    wait_for("a to start", || running_files(&first) == ["a.lean"]);
    footprint.store(1500, SeqCst);
    wait_for("the first server to leave", || s.left.load(SeqCst) != 0);
    first.join();
    s.left.store(0, SeqCst);
    let (second, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    wait_for("a to start again", || running_files(&second) == ["a.lean"]);
    footprint.store(1500, SeqCst);
    wait_for("the second server to leave", || s.left.load(SeqCst) != 0);
    second.join();
    let (third, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    assert_eq!(wait_out(client), answered("a.lean", "sleep 60000\n"));
    stop(third);
    // One "retry" from each server that left, or more when the client sent again before a leaving
    // server closed its socket; then the answer.
    let p = paths(&s.verdicts_on_disk());
    assert_eq!(p.last().map(String::as_str), Some("engine"), "{p:?}");
    assert!(p.len() >= 3 && p[..p.len() - 1].iter().all(|x| x == "retry"), "{p:?}");
}

#[test]
fn clients_of_the_file_transport_are_sent_to_the_next_server_too() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.memory_abort_bytes = 4000;
    s.cfg.memory_poll_ms = 20;
    let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let spool = s.cfg.spool.clone().unwrap();
    let over_spool = |file: &str| {
        let mut c = s.patient_client(10_000);
        c.env("LEANFAST_TRANSPORT", "spool").env("LEANFAST_SPOOL", &spool).env_remove("LEANFAST_SOCKET").arg(file);
        c.spawn().unwrap()
    };
    let a = s.file("a.lean", "sleep 1500\n-- a\n");
    let b = s.file("b.lean", "x\n");
    let running = over_spool(&a);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);
    footprint.store(5000, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    server.join();
    // Between the two servers: the sign in the spool directory makes this client wait.
    let arriving = over_spool(&b);
    thread::sleep(Duration::from_millis(200));
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    assert_eq!(wait_out(running), answered("a.lean", "sleep 1500\n-- a\n"));
    assert_eq!(wait_out(arriving), answered("b.lean", "x\n"));
    stop(next);
}

#[test]
fn a_client_uses_a_configuration_file_that_has_a_setting_it_does_not_know() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    let file = s.dir.join("newer.json");
    let text = format!(
        r#"{{"stock_lean": "{}", "socket": "{}", "transport": "socket", "a_setting_of_next_year": {{"x": 1}}}}"#,
        s.cfg.stock_lean.display(),
        s.cfg.socket.display()
    );
    fs::write(&file, text).unwrap();
    let run = || {
        let mut c = s.client();
        c.env_remove("LEANFAST_SOCKET").env_remove("LEANFAST_TRANSPORT");
        Ran::from(c.env("LEANFAST_CONFIG", &file).arg(&f).output().unwrap())
    };
    assert_eq!(run(), s.no_server(0));
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(run(), verdict_of("a.lean", "x\n", 0));
    stop(server);
}

#[test]
fn a_client_sends_its_request_again_until_a_server_answers_or_the_wait_is_over() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    let patient = |wait_ms: u64| {
        let t0 = Instant::now();
        let out = Ran::from(s.patient_client(wait_ms).arg(&f).output().unwrap());
        (out, t0.elapsed())
    };

    // Nothing comes: 75 and one line when the wait is over, nothing before.
    let (out, took) = patient(600);
    assert_eq!(out, s.no_server(600));
    assert!(took >= Duration::from_millis(550) && took < Duration::from_secs(5), "{took:?}");

    // A server that comes within the wait answers.
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    thread::sleep(Duration::from_millis(300));
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(wait_out(waiting), answered("a.lean", "x\n"));
    stop(server);

    // A connection that breaks is a server that died: wait for the next one and send again.
    let l = std::os::unix::net::UnixListener::bind(&s.cfg.socket).unwrap();
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    {
        use std::io::Read;
        let (mut c, _) = l.accept().unwrap();
        let mut head = [0u8; 8];
        c.read_exact(&mut head).unwrap();
    }
    drop(l);
    fs::remove_file(&s.cfg.socket).unwrap();
    thread::sleep(Duration::from_millis(200));
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(wait_out(waiting), answered("a.lean", "x\n"));
    stop(server);

    // Servers that take the request and then leave or die, as many times as the test says: `retry`
    // answers "retry", otherwise the server says the check runs (or, `queued`, sends a heartbeat) and
    // closes the connection. The frames it was sent come back.
    let serve = |times: usize, retry: bool, queued: bool| {
        let _ = fs::remove_file(&s.cfg.socket);
        let l = std::os::unix::net::UnixListener::bind(&s.cfg.socket).unwrap();
        thread::spawn(move || {
            use std::io::{Read, Write};
            let mut got = Vec::new();
            for instance in 0..times {
                let (mut c, _) = l.accept().unwrap();
                let mut head = [0u8; 8];
                c.read_exact(&mut head).unwrap();
                let mut body = vec![0u8; u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize];
                c.read_exact(&mut body).unwrap();
                let frame = if retry {
                    Response::Retry { instance: instance as u64, reason: "the server is restarting".into() }
                } else if queued {
                    Response::Heartbeat
                } else {
                    Response::Running
                };
                c.write_all(&frame.encode()).unwrap();
                got.push(match Request::decode(&body).unwrap() {
                    Request::Check(m) => m.env,
                    r => panic!("{r:?}"),
                });
            }
            got
        })
    };
    let suspect = |env: &Vec<(String, String)>| env.iter().any(|(k, _)| k == lf_core::proto::SUSPECT_ENV);
    // Each that leaves says so: the client goes on, and the server after them answers.
    let leaving = serve(3, true, false);
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    leaving.join().unwrap();
    fs::remove_file(&s.cfg.socket).unwrap();
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(wait_out(waiting), answered("a.lean", "x\n"));
    stop(server);
    // A file that takes the server down each time it runs is not sent to every server that follows:
    // after the third, it runs alone once more (a suspect: the solo lane, isolated), and an end of the
    // server during that run gives it up.
    let dying = serve(4, false, false);
    let out = wait_out(s.patient_client(10_000).arg(&f).spawn().unwrap());
    let envs = dying.join().unwrap();
    assert_eq!(envs.iter().map(suspect).collect::<Vec<_>>(), [false, false, false, true]);
    assert!(envs.iter().all(|e| e.iter().any(|(k, _)| k == lf_core::proto::BEATS_ENV)));
    assert_eq!((out.code, out.stdout.as_str()), (Some(70), ""));
    let want = "leanfast: internal error: the server ended 3 times while this request's check ran (the connection to the server broke: ";
    let alone = format!("\nleanfast: run alone once more by {}: internal error: the server ended 1 times while this request's check ran", s.cfg.socket.display());
    assert!(out.stderr.starts_with(want) && out.stderr.contains(&alone) && out.stderr.ends_with("; this file could not be checked\n"), "{out:?}");
    // Run alone, it is answered: that answer is the request's.
    let dying = serve(3, false, false);
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    dying.join().unwrap();
    fs::remove_file(&s.cfg.socket).unwrap();
    let server = s.start(Arc::new(FakeEngine::default()));
    let out = wait_out(waiting);
    assert_eq!((out.code, &out.stdout), (Some(0), &answered("a.lean", "x\n").stdout), "{out:?}");
    let want = format!("leanfast: answered by {} when run alone once more: internal error: the server ended 3 times while this request's check ran", s.cfg.socket.display());
    assert!(out.stderr.starts_with(&want), "{out:?}");
    stop(server);
    // Ends of the server while the request was queued (heartbeats, never that it runs) are another
    // check's: not counted against it, however many up to `QUEUED_LIMIT`; the server after them answers.
    let dying = serve(8, false, true);
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    assert!(dying.join().unwrap().iter().all(|e| !suspect(e)));
    fs::remove_file(&s.cfg.socket).unwrap();
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(wait_out(waiting), answered("a.lean", "x\n"));
    stop(server);

    // Servers that break the connection as they leave on purpose (a restart, for memory: they record
    // it) are not counted, however many: the server after them answers. The RC1 box's 14 heavy checks
    // were answered "the server ended 10 times while it had this request" by this count.
    let socket = s.cfg.socket.clone();
    let leaving = {
        let _ = fs::remove_file(&socket);
        let l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let socket = socket.clone();
        thread::spawn(move || {
            use std::io::{Read, Write};
            for _ in 0..5 {
                let (mut c, _) = l.accept().unwrap();
                let mut head = [0u8; 8];
                c.read_exact(&mut head).unwrap();
                let mut body = vec![0u8; u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize];
                c.read_exact(&mut body).unwrap();
                c.write_all(&Response::Heartbeat.encode()).unwrap();
                lf_core::restart::record(&socket, "memory", "footprint over the abort limit", Some(1));
            }
        })
    };
    let waiting = s.patient_client(10_000).arg(&f).spawn().unwrap();
    leaving.join().unwrap();
    fs::remove_file(&socket).unwrap();
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(wait_out(waiting), answered("a.lean", "x\n"));
    stop(server);
}

#[test]
fn the_engines_reason_for_declining_is_passed_on_and_counted() {
    let s = Scratch::new();
    let server = s.start(Arc::new(FakeEngine::default()));
    let many = "initializers of 39 modules that this header does not import have run in this process";
    let few = "initializers of 2 modules that this header does not import have run in this process";
    let cwd = "the working directory is not the server's";
    // Each file is declined twice, the second time in its isolated rerun.
    for (i, why) in [many, few, cwd].iter().enumerate() {
        let f = s.file(&format!("d{i}.lean"), &format!("decline {why}\n"));
        let check = 2 * i + 2;
        assert_eq!(s.run(&[&f]), internal_error(&format!("the engine declined: {why} (check {check})")));
    }
    let v = s.verdicts(&server);
    assert_eq!(v[0].get("reason").unwrap().as_str(), Some(format!("the engine declined: {many}").as_str()));
    assert_eq!(paths(&v), ["rerun", "error", "rerun", "error", "rerun", "error"]);
    let st = status(&server);
    let class = "initializers of N modules that this header does not import have run in this process";
    assert_eq!(num(&st, &["declines", class]), 4);
    assert_eq!(num(&st, &["declines", cwd]), 2);
    assert_eq!(num(&st, &["answers", "error"]), 3);

    // A benchmark marks the end of one phase: that answer still shows the phase, the next starts at zero.
    let ok = s.file("ok.lean", "x\n");
    assert_eq!(s.run(&[&ok]), verdict_of("ok.lean", "x\n", 0));
    server.flush();
    assert_eq!(s.run(&[&ok]), verdict_of("ok.lean", "x\n", 0));
    let st = Json::parse(&leanfastd::control::text(&s.cfg.socket, &Request::StatusReset).unwrap()).unwrap();
    let since = |st: &Json, path: &[&str]| num(st.get("since_reset").unwrap(), path);
    assert_eq!(since(&st, &["requests"]), 5);
    assert_eq!(
        (since(&st, &["answers", "engine"]), since(&st, &["answers", "cache"]), since(&st, &["answers", "error"])),
        (1, 1, 3)
    );
    assert_eq!(since(&st, &["declines", class]), 4);
    let st = status(&server);
    assert_eq!(since(&st, &["requests"]), 0);
    assert_eq!(st.get("since_reset").unwrap().get("declines").unwrap().to_string(), "{}");
    assert_eq!((since(&st, &["answers", "engine"]), since(&st, &["answers", "error"])), (0, 0));
    let f = s.file("d9.lean", &format!("decline {few}\n"));
    s.run(&[&f]);
    assert_eq!(s.run(&[&ok]), verdict_of("ok.lean", "x\n", 0));
    let st = status(&server);
    assert_eq!((since(&st, &["requests"]), since(&st, &["answers", "cache"]), since(&st, &["declines", class])), (2, 1, 2));
    // The figures since start are not touched.
    assert_eq!((num(&st, &["declines", class]), num(&st, &["answers", "error"]), num(&st, &["answers", "cache"])), (6, 4, 2));
    stop(server);
}

#[test]
fn one_check_is_admitted_even_above_the_soft_limit() {
    let mut s = Scratch::new();
    s.cfg.memory_soft_bytes = 1000;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    set_footprint(&server, &footprint, 5000);
    let files: Vec<String> = (0..3).map(|i| s.file(&format!("s{i}.lean"), &format!("sleep 100\n-- {i}\n"))).collect();
    let children: Vec<_> = files.iter().map(|f| s.spawn(&[f])).collect();
    for c in children {
        assert_eq!(c.wait_with_output().unwrap().status.code(), Some(0));
    }
    assert_eq!(engine.max_active.load(SeqCst), 1, "one at a time while over the soft limit");
    stop(server);
}

#[test]
fn with_per_check_memory_the_watchdog_cancels_the_largest_check() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 60_000;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let mut children = Vec::new();
    for (i, mem) in [100, 900, 300].iter().enumerate() {
        let f = s.file(&format!("w{i}.lean"), &format!("sleep 60000 mem={mem}\n"));
        children.push(s.spawn(&[&f]));
        wait_for("the check to start", || running_ids(&server).len() == i + 1);
    }
    // The server counts a check as running before the engine's thread has anything to report for it.
    wait_for("the engine to report memory for every check", || engine.memory_reports() == 3);
    footprint.store(5000, SeqCst);
    let biggest = children.remove(1);
    assert_eq!(Ran::from(biggest.wait_with_output().unwrap()), killed(137, "killed: memory limit"));
    assert_eq!(running_files(&server), ["w0.lean", "w2.lean"]);
    let v = s.verdicts(&server);
    assert_eq!(v[0].get("events").unwrap().to_string(), r#"["quarantined","memory_victim","memory_killed","server_killed"]"#);
    stop(server);
    for c in children {
        c.wait_with_output().unwrap();
    }
}

/// The answer for a check stopped for being over its own limit, with the figures the decision used.
fn over_own_limit(engine_mb: u64, own_mb: u64) -> Ran {
    killed(137, &format!("killed: over the memory limit (the engine's figure {engine_mb} MB, its own threads touched {own_mb} MB)"))
}

/// What a check's threads touched counts every page the allocator gave back and faulted in again
/// (decide's array churn: 0.1 GB/s touched at 5 GB held). The per-check limit acts on its share of the
/// process's real growth: a check that touches 100 GB at 2 GB live is never stopped; one that really
/// holds 30 GB is.
#[test]
fn churn_is_not_memory_a_check_is_stopped_for_what_it_holds_not_for_what_it_touched() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 24_000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    footprint.store(500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    // 2 GB at the start, 66 MB more touched every ms: over 100 GB touched in 1.5 s, 2 GB live
    let churn = format!("sleep 1500 own={} owngrow={}\n-- churn\n", 2000 * MB, 66 * MB);
    let child = s.spawn(&[&s.file("churn.lean", &churn)]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    footprint.store(2500 * MB, SeqCst);
    assert_eq!(wait_out(child), answered("churn.lean", &churn));
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "check_limit_cancels"]), 0);
    // 30 GB really held: stopped
    let held = format!("sleep 60000 own={}\n-- held\n", 30_000 * MB);
    let child = s.spawn(&[&s.file("held.lean", &held)]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    footprint.store(30_500 * MB, SeqCst);
    let out = wait_out(child);
    assert_eq!(out.code, Some(137), "{out:?}");
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 1);
    stop(server);
}

/// Soak rc6 cascade: memory a given-up check holds (parked, or left behind when its thread ended after
/// a forced stop) is in the footprint but in no running check's touched pages. Counted as the running
/// checks' real growth it made a churner's floor all it touched, and it was stopped for memory it
/// never held. What given-up checks hold is taken out of the real growth until the server is idle.
#[test]
fn memory_a_given_up_check_left_behind_is_not_charged_to_the_checks_still_running() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 3000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    s.cfg.cancel_grace_s = 0.3;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    footprint.store(500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    // a churner: touched 4 GB, holds 0.5 GB (the engine's estimate counts the whole process's growth)
    let churn = format!("sleep 5000 mem={} own={}\n-- churn\n", 12_000 * MB, 4000 * MB);
    let churner = s.spawn(&[&s.file("churn.lean", &churn)]);
    wait_for("the churner to run", || running_files(&server).len() == 1);
    footprint.store(1000 * MB, SeqCst);
    // a check that really holds 10 GB, is stopped for it, ignores its cancel, is given up, and whose
    // thread ends 1.5 s in, leaving its 10 GB behind
    let hog = s.spawn(&[&s.file("hog.lean", &format!("hang 1500 mem={} own={}\n", 10_000 * MB, 10_000 * MB))]);
    wait_for("the hog to run", || running_files(&server).len() == 2);
    footprint.store(11_000 * MB, SeqCst);
    wait_for("the hog to be given up", || engine.kills.load(SeqCst) == 1);
    wait_for("the hog's thread to end", || engine.own_total() == 4000 * MB);
    thread::sleep(Duration::from_millis(100));
    let st = status(&server);
    assert!(num(&st, &["memory", "given_up_held_bytes"]) >= 9000 * MB, "{st}");
    // the churner runs to its end
    assert_eq!(wait_out(churner), answered("churn.lean", &churn));
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 1);
    stop(server);
    let _ = wait_out(hog);
}

/// Soak 3: a churner (109 GB touched) beside checks that really held memory was charged most of the
/// process's growth by its proportional share (24 GB) and stopped. Stops go by the least a check can
/// hold: the growth left after every other check is charged all it touched. The churner beside three
/// holders is not stopped (share 5.7 GB, at least 0.5 GB); a check that holds 4 GB beside the same
/// holders is (at least 4 GB).
#[test]
fn a_churner_beside_checks_that_hold_memory_is_not_stopped_for_theirs() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 8;
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 3000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    footprint.store(500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    let holders: Vec<_> =
        (0..3).map(|i| s.spawn(&[&s.file(&format!("h{i}.lean"), &format!("sleep 60000 own={}\n-- h{i}\n", 2500 * MB))])).collect();
    wait_for("the holders to run", || running_files(&server).len() == 3);
    footprint.store((500 + 3 * 2500) * MB, SeqCst);
    // touched 20 GB, holds 0.5 GB
    let churn = format!("sleep 1000 own={}\n-- churn\n", 20_000 * MB);
    let child = s.spawn(&[&s.file("churn.lean", &churn)]);
    wait_for("the churner to run", || running_files(&server).len() == 4);
    footprint.store((500 + 3 * 2500 + 500) * MB, SeqCst);
    assert_eq!(wait_out(child), answered("churn.lean", &churn));
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 0);
    footprint.store((500 + 3 * 2500) * MB, SeqCst);
    // holds 4 GB beside the same holders: stopped
    let hog = format!("sleep 60000 own={}\n-- hog\n", 4000 * MB);
    let child = s.spawn(&[&s.file("hog.lean", &hog)]);
    wait_for("the hog to run", || running_files(&server).len() == 4);
    footprint.store((500 + 3 * 2500 + 4000) * MB, SeqCst);
    let out = wait_out(child);
    assert_eq!(out.code, Some(137), "{out:?}");
    assert_eq!(num(&status(&server), &["memory", "check_limit_cancels"]), 1);
    stop(server);
    for h in holders {
        let _ = wait_out(h);
    }
}

#[test]
fn a_check_over_the_per_check_limit_by_its_own_threads_is_killed_at_once_whatever_the_process_holds() {
    let mut s = Scratch::new();
    // No limit for the process; the escalation's settings are there to show that it stays out of this.
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 2000;
    s.cfg.memory_drain_s = 5.0;
    let engine = Arc::new(FakeEngine::default());
    engine.threads_hidden.store(true, SeqCst);
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    // (file, engine's figure, own threads) in MB. Only "at" and "far" are over by their own threads: the
    // engine's figure is the growth of the whole process, and "beside" is not charged with it.
    let files = [("under.lean", 999, 999), ("at.lean", 1000, 1000), ("far.lean", 5000, 5000), ("beside.lean", 5000, 10)];
    let names: Vec<String> =
        files.iter().map(|(name, mem, own)| s.file(name, &format!("sleep 60000 mem={} own={}\n", mem * MB, own * MB))).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut running = start_in_order(&s, &server, &refs, false);
    wait_for("the engine to have a figure for every check", || engine.memory_reports() == 4);
    let cancels = |server: &leanfastd::Server| num(&status(server), &["memory", "check_limit_cancels"]);
    assert_eq!((cancels(&server), num(&status(&server), &["memory", "check_limit_bytes"])), (0, 1000 * MB));
    engine.threads_hidden.store(false, SeqCst);
    // Both go at once, without a cool-down between them.
    let t0 = Instant::now();
    assert_eq!(wait_out(running.remove(2)), over_own_limit(5000, 5000));
    assert_eq!(wait_out(running.remove(1)), over_own_limit(1000, 1000));
    assert!(t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());
    thread::sleep(Duration::from_millis(150));
    assert_eq!((running_files(&server), cancels(&server)), (vec!["under.lean".to_string(), "beside.lean".to_string()], 2));
    // The process was never over a limit: nothing was released, shed or drained, and checks start.
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "sheds"]), num(&st, &["memory", "release_requests"]), admission(&server)), (0, 0, "open".to_string()));
    let own: Vec<(String, u64)> = st.get("checks").unwrap().as_arr().unwrap().iter()
        .map(|c| (c.get("file").unwrap().as_str().unwrap().to_string(), c.get("mem_thread_bytes").and_then(Json::as_u64).unwrap_or(u64::MAX)))
        .collect();
    assert_eq!(own, [("under.lean".to_string(), 999 * MB), ("beside.lean".to_string(), 10 * MB)]);
    assert_eq!(s.run(&[&s.file("next.lean", "x\n")]), answered("next.lean", "x\n"));
    stop(server);
    for c in running {
        assert_eq!(wait_out(c), s.no_server(0));
    }
    let mut p = paths(&s.verdicts_on_disk());
    p.sort();
    assert_eq!(p, ["engine", "memory", "memory", "retry", "retry"]);
}

#[test]
fn a_check_over_its_own_limit_is_killed_at_once_and_quarantined() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let big = format!("sleep 60000 mem={} own={}\n", 5000 * MB, 4000 * MB);
    let f = s.file("big.lean", &big);
    // Its own threads touched the memory: that is evidence enough. It does not run again. The answer
    // names both figures; its record is charged its own 4000 MB, not the engine's 5000 (`charge`).
    assert_eq!(s.run(&[&f]), over_own_limit(5000, 4000));
    assert_eq!(engine.calls.load(SeqCst), 1);
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["memory"]);
    assert_eq!(v[0].get("events").unwrap().to_string(), r#"["quarantined","check_limit","memory_killed","server_killed"]"#);
    assert_eq!((ms_of(&v[0], &["mem_last_mb"]), ms_of(&v[0], &["mem_thread_mb"])), (4000.0, 4000.0), "{}", v[0]);
    // Now in quarantine: the same bytes are answered "killed" at once, with the stored reason.
    let g = s.file("again.lean", &big);
    let hit = "killed: over the memory limit (this file was stopped for memory at ";
    let ran = s.run(&[&g]);
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(137), ""));
    assert!(ran.stderr.starts_with(&format!("leanfast: {hit}")) && ran.stderr.contains("its own threads touched 4000 MB"), "{ran:?}");
    assert_eq!(engine.calls.load(SeqCst), 1);
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "retries"]), num(&st, &["memory", "killed"]), num(&st, &["counters", "killed"])), (0, 2, 2));
    assert_eq!(num(&st, &["quarantine", "added"]), 1);
    // Every answer the server gave "killed" on its own authority is in the log as such.
    let v = s.verdicts(&server);
    let own: Vec<u64> = v.iter().filter(|l| l.get("events").is_some_and(|e| e.to_string().contains("\"server_killed\""))).map(|l| num(l, &["seq"])).collect();
    assert_eq!(own, [1, 2]);
    stop(server);
}

#[test]
fn a_neighbour_stopped_at_the_hard_limit_runs_again_and_answers_as_if_undisturbed() {
    let mut s = Scratch::new();
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 60_000;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    // Without figures per check the one running longest goes: here the innocent neighbour.
    let text = "sleep 800\n-- neighbour\n";
    let a = s.file("a.lean", text);
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a, &b], false);
    footprint.store(5000, SeqCst);
    wait_for("a to be stopped", || checks_by_state(&server, "held") == ["a.lean"]);
    assert_eq!(running_files(&server), ["b.lean"]);
    // The memory comes back: a runs again, first, and answers as a run nobody disturbed.
    footprint.store(10, SeqCst);
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", text));
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["memory_retry", "engine"]);
    assert_eq!((v[0].get("reason").unwrap().as_str(), v[1].get("events").unwrap().to_string()), (Some("stopped for memory: requeued: heavy lane, runs again in the server (the engine gave no figure)"), r#"["retried","heavy"]"#.to_string()));
    assert_eq!((num(&v[1], &["code"]), num(&status(&server), &["quarantine", "added"])), (0, 0));
    stop(server);
    assert_eq!(wait_out(running.remove(0)), s.no_server(0));
}

/// A check cut for something other than memory (its client left, an operator cancelled it) keeps
/// the whole `cancel_grace_s` to see its cancel even while it grows, as long as the footprint is under
/// the soft limit: early force is for memory. Given up after the grace, neither is quarantined: that a
/// check could not be stopped is no evidence against its file, which is checked as usual next time.
#[test]
fn a_check_cut_for_something_else_than_memory_keeps_its_grace_while_it_grows() {
    let mut s = Scratch::new();
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_kill_wait_s = 0.2;
    s.cfg.cancel_grace_s = 1.5;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let gone = s.file("gone.lean", "hang 6000 mem=3000 grow=5 own=3000 owngrow=5\n");
    let mut child = s.spawn(&[&gone]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("the departure to be seen", || num(&status(&server), &["counters", "clients_gone"]) == 1);
    thread::sleep(Duration::from_millis(800));
    assert_eq!(engine.kills.load(SeqCst), 0, "not stopped by force before its grace");
    wait_for("the check to be given up", || engine.kills.load(SeqCst) == 1);
    assert!(t0.elapsed() >= Duration::from_millis(1400), "{:?}", t0.elapsed());
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "early_kills"]), num(&st, &["lost_threads"]), num(&st, &["quarantine", "added"])), (0, 1, 0));

    // The operator's cancel: the same grace, and no quarantine either.
    let api = s.file("api.lean", "hang 6000 mem=3000 grow=5 own=3000 owngrow=5\n-- api\n");
    let child = s.spawn(&[&api]);
    wait_for("the check to start", || running_files(&server).contains(&"api.lean".to_string()));
    let id = running_ids(&server).into_iter().find(|c| c.1 == "api.lean").unwrap().0;
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id)).unwrap();
    assert_eq!(Ran::from(child.wait_with_output().unwrap()), killed(130, "killed: cancelled"));
    thread::sleep(Duration::from_millis(800));
    assert_eq!(engine.kills.load(SeqCst), 1);
    wait_for("the check to be given up", || engine.kills.load(SeqCst) == 2);
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "early_kills"]), num(&st, &["quarantine", "added"])), (0, 0));
    stop(server);
}

/// A neighbour stopped for somebody else's memory that does not stop when cancelled is given up after
/// the grace, but it is a victim: no quarantine; it runs again once the memory is back and answers.
#[test]
fn a_memory_victim_that_ignores_its_cancel_is_given_up_runs_again_and_is_not_quarantined() {
    let mut s = Scratch::new();
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 60_000;
    s.cfg.cancel_grace_s = 0.3;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    // Without figures per check the one running longest goes: here the neighbour that hangs.
    let text = "hang 1200\n-- neighbour\n";
    let a = s.file("a.lean", text);
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a, &b], false);
    footprint.store(5000, SeqCst);
    wait_for("a to be given up", || engine.kills.load(SeqCst) == 1);
    footprint.store(10, SeqCst);
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", text));
    // a, b, and a again
    assert_eq!((engine.calls.load(SeqCst), num(&status(&server), &["quarantine", "added"])), (3, 0));
    stop(server);
    assert_eq!(wait_out(running.remove(0)), s.no_server(0));
}

/// One deadline per request: a check stopped for memory and run again has what is left of
/// `timeout_s` after the run time of its first attempt; the time it waited to run again does not count.
#[test]
fn a_rerun_does_not_restart_the_requests_deadline() {
    let mut s = Scratch::new();
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 60_000;
    s.cfg.timeout_s = 4.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let mut running = start_in_order(&s, &server, &[&a], false);
    // a's run counts from its own start: on a loaded machine b can take a second or more to start
    let a_started = Instant::now();
    running.extend(start_in_order(&s, &server, &[&b], false));
    thread::sleep(Duration::from_millis(2500).saturating_sub(a_started.elapsed()));
    footprint.store(5000, SeqCst);
    wait_for("a to be stopped", || checks_by_state(&server, "held") == ["a.lean"]);
    // held for a while: waiting does not count
    thread::sleep(Duration::from_millis(1500));
    let back = Instant::now();
    footprint.store(10, SeqCst);
    assert_eq!(wait_out(running.remove(0)), killed(124, "killed: timeout after 4 s"));
    // at most 1.5 s of its 4 s were left; a deadline started again would give it 4 s
    let second = back.elapsed();
    assert!(second < Duration::from_millis(3000), "the rerun had {second:?}: its deadline started again");
    stop(server);
    let _ = wait_out(running.remove(0));
}

#[test]
fn a_memory_victim_that_keeps_growing_after_its_cancel_is_stopped_by_force_at_once() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 0;
    s.cfg.memory_kill_wait_s = 0.3;
    // The ladder's own grace is far away.
    s.cfg.cancel_grace_s = 60.0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let stopping = |server: &leanfastd::Server| {
        let st = status(server);
        let checks = st.get("checks").unwrap().as_arr().unwrap();
        checks.iter().filter(|c| c.get("state").unwrap().as_str() == Some("stopping")).map(|c| c.get("file").unwrap().as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    // Both ignore their cancellation. One grows on; the other holds what it held at the cancel. The
    // second is cancelled only when the first was given up on: one victim at a time.
    let flat = s.file("flat.lean", "hang 4000 mem=2000 own=2000\n");
    // 0.5 MB/ms: past `FORCE_MIN_GROWTH` well within `memory_kill_wait_s`, far from `EARLY_FORCE_GROWTH`.
    let grows = s.file("grows.lean", "hang 4000 mem=3000 grow=500000 own=3000 owngrow=500000\n");
    let t0 = Instant::now();
    // its figures at the stop depend on when the poll came
    let ran = s.run(&[&grows]);
    assert!(ran.code == Some(137) && ran.stderr.starts_with("leanfast: killed: over the memory limit (the engine's figure"), "{ran:?}");
    assert_eq!(s.run(&[&flat]), over_own_limit(0, 0));
    wait_for("the growing check to be stopped by force", || engine.kills.load(SeqCst) == 1);
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4), "{took:?}");
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "early_kills"]), num(&st, &["lost_threads"]), num(&st, &["memory", "check_limit_cancels"])), (1, 1, 2));
    // The flat one is still given its time.
    thread::sleep(Duration::from_millis(400));
    assert_eq!((stopping(&server), engine.kills.load(SeqCst)), (vec!["flat.lean".to_string()], 1));
    stop(server);

    // "memory_kill_wait_s": 0 gives every check the grace.
    s.cfg.memory_kill_wait_s = 0.0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    assert_eq!(s.run(&[&s.file("grows2.lean", "hang 1500 mem=3000 grow=500000 own=3000 owngrow=500000\n-- 2\n")]).code, Some(137));
    thread::sleep(Duration::from_millis(600));
    assert_eq!((stopping(&server), engine.kills.load(SeqCst)), (vec!["grows2.lean".to_string()], 0));
    stop(server);
}

/// rc6 soak: without the allocator's count a check's figure is what its threads touched, which grows
/// with every page freed and touched again. A memory victim that churns (its threads touch more, the
/// footprint does not grow) is not growing: it keeps its grace, and is not stopped by force.
#[test]
fn a_memory_victim_that_only_churns_after_its_cancel_keeps_its_grace() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 0;
    s.cfg.memory_kill_wait_s = 0.2;
    s.cfg.cancel_grace_s = 60.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    // touches 2 GB more every second, holds no more: the footprint stays where it is, above the
    // idle base by more than it touched (its figure is not scaled down)
    let churns = s.file("churns.lean", &format!("hang 3000 mem=3000 own=3000 owngrow={}\n", 2 * MB));
    let client = s.spawn(&[&churns]);
    wait_for("it to run", || running_files(&server) == ["churns.lean"]);
    footprint.store(100 << 30, SeqCst);
    let out = wait_out(client);
    assert!(out.code == Some(137) && out.stderr.starts_with("leanfast: killed: over the memory limit"), "{out:?}");
    thread::sleep(Duration::from_millis(1200));
    let st = status(&server);
    assert_eq!((engine.kills.load(SeqCst), num(&st, &["memory", "early_kills"])), (0, 0), "{st}");
    stop(server);
}

/// Soak 3: a memory victim grew 4.6 -> 20.2 GB in the 2.3 s it was given to see its cancel. Past 1 GB
/// of real growth since its cancel, the first poll that sees it grow gives it up, however long
/// `memory_kill_wait_s` is; one that grows slowly keeps that wait.
#[test]
fn a_memory_victim_that_grows_fast_after_its_cancel_is_given_up_at_once() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 0;
    s.cfg.memory_kill_wait_s = 30.0;
    s.cfg.cancel_grace_s = 60.0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    // 4 MB a millisecond: 1 GB more about 0.25 s after its cancel
    let fast = s.file("fast.lean", &format!("hang 4000 own={} owngrow={}\n", 1500 * MB, 4 * MB));
    let t0 = Instant::now();
    assert_eq!(s.run(&[&fast]).code, Some(137));
    wait_for("the fast grower to be given up", || engine.kills.load(SeqCst) == 1);
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(num(&status(&server), &["memory", "early_kills"]), 1);
    stop(server);
    // 0.1 MB a millisecond: 60 MB in 0.6 s, under 1 GB: it keeps its wait
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let slow = s.file("slow.lean", &format!("hang 1500 own={} owngrow={}\n-- slow\n", 1500 * MB, MB / 10));
    assert_eq!(s.run(&[&slow]).code, Some(137));
    thread::sleep(Duration::from_millis(600));
    assert_eq!((engine.kills.load(SeqCst), num(&status(&server), &["memory", "early_kills"])), (0, 0));
    stop(server);
}

#[test]
fn memory_held_by_engine_processes_counts_towards_the_limits() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_hard_bytes = 2000;
    s.cfg.memory_poll_ms = 20;
    let engine = Arc::new(FakeEngine::default());
    let (server, _footprint) = with_fake_footprint(&s, engine.clone(), ServerOptions::default());
    let f = s.file("x.lean", "sleep 60000\n");
    let child = s.spawn(&[&f]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    engine.external.store(5000, SeqCst);
    assert_eq!(Ran::from(child.wait_with_output().unwrap()), killed(137, "killed: memory limit"));
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "external_bytes"]), 5000);
    assert_eq!(num(&st, &["memory", "footprint_bytes"]), 5010);
    stop(server);
}

#[test]
fn stock_engine_reports_the_memory_of_its_child_processes() {
    let mut s = Scratch::new();
    fs::write(&s.cfg.stock_lean, "#!/bin/sh\nexec sleep 30\n").unwrap();
    s.cfg.memory_poll_ms = 20;
    let server = s.start(Arc::new(leanfastd::engines::StockEngine::new(&s.cfg.stock_lean)));
    let f = s.file("a.lean", "x\n");
    let mut child = s.spawn(&[&f]);
    wait_for("the child's memory to show", || {
        let st = status(&server);
        let checks = st.get("checks").unwrap().as_arr().unwrap();
        checks.first().and_then(|c| c.get("mem_bytes")).and_then(Json::as_u64).is_some_and(|m| m > 0)
            && num(&st, &["memory", "external_bytes"]) > 0
    });
    // The client goes away: the check is cancelled, the child killed, its memory no longer counted.
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("the child to be gone", || {
        let st = status(&server);
        num(&st, &["running"]) == 0 && num(&st, &["memory", "external_bytes"]) == 0
    });
    stop(server);
}

fn oldest_check(running: &[InFlightInfo]) -> Option<u64> {
    running.iter().map(|c| c.id).min()
}

#[test]
fn the_victim_policy_can_be_replaced() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let opts = ServerOptions { shed_victim: oldest_check, ..ServerOptions::default() };
    let server = s.start_with(engine, opts);
    let mut children = Vec::new();
    for i in 0..2 {
        let f = s.file(&format!("v{i}.lean"), &format!("sleep 60000\n-- {i}\n"));
        children.push(s.spawn(&[&f]));
        wait_for("the check to start", || running_ids(&server).len() == i + 1);
    }
    leanfastd::control::text(&s.cfg.socket, &Request::Shed).unwrap();
    wait_for("one check to go", || running_ids(&server).len() == 1);
    assert_eq!(running_ids(&server)[0].1, "v1.lean");
    stop(server);
    for c in children {
        c.wait_with_output().unwrap();
    }
}

/// What the fake engine saw, as (file name, contents).
fn seen(engine: &FakeEngine) -> Vec<(String, String)> {
    engine.seen.lock().unwrap().iter().map(|[file, text, ..]| (file.clone(), text.clone())).collect()
}

fn warm_status(server: &leanfastd::Server, member: &str) -> u64 {
    num(&status(server), &["warm", member])
}

fn warm_table(s: &Scratch) -> Vec<(String, u64)> {
    let table = leanfastd::warm::Table::load(&s.cfg.store.join("warm.json"));
    table.most_used(99).into_iter().map(|e| (e.header, e.uses)).collect()
}

const WARM: &str = "_leanfast_warm.lean";

#[test]
fn a_new_server_warms_the_headers_of_recent_checks_the_most_used_first() {
    let mut s = Scratch::new();
    s.cfg.warm_headers = 2;
    let first = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(status(&first).get("warm").unwrap().to_string(), r#"{"headers":0,"done":0,"skipped":0,"gone":0,"pending":0,"running":false,"ms":0}"#);
    // Three checks with one header (comments apart), two with another, one with a third.
    let files = [
        ("a.lean", "import A\nimport B\n\nx\n"),
        ("b.lean", "-- about b\nimport A  -- first\n\nimport B\ny\n"),
        ("c.lean", "import C\nz\n"),
        ("d.lean", "import D\nw\n"),
        ("c2.lean", "import C\nzz\n"),
        ("a2.lean", "/- a\n   comment -/\nimport A\nimport B\nxx\n"),
    ];
    for (name, text) in files {
        assert_eq!(s.run(&[&s.file(name, text)]), answered(name, text));
    }
    // An answer from the cache and a check the engine declined are no uses.
    assert_eq!(s.run(&["a.lean"]), answered("a.lean", files[0].1));
    let declined = s.run(&[&s.file("e.lean", "decline busy\n")]);
    assert_eq!((declined.code, declined.stdout.as_str()), (Some(70), ""));
    assert!(declined.stderr.starts_with("leanfast: internal error: the engine declined: busy (check "), "{declined:?}");
    let lines = s.verdicts(&first).len();
    stop(first);
    let (ab, c, d) = ("import A\nimport B\n".to_string(), "import C\n".to_string(), "import D\n".to_string());
    assert_eq!(warm_table(&s), [(ab.clone(), 3), (c.clone(), 2), (d.clone(), 1)]);

    // The next server checks the two most used headers by themselves, in the directory and with the
    // environment of their last use, and tells nobody.
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    wait_for("the warm-up", || warm_status(&next, "done") == 2);
    let work = s.work().to_str().unwrap().to_string();
    let none = String::new();
    assert_eq!(*engine.seen.lock().unwrap(), [[WARM.to_string(), ab.clone(), work.clone(), none.clone()], [WARM.to_string(), c.clone(), work, none]]);
    let st = status(&next);
    assert_eq!((num(&st, &["warm", "headers"]), num(&st, &["warm", "skipped"]), num(&st, &["warm", "pending"])), (2, 0, 0));
    assert_eq!(st.get("warm").unwrap().get("running").unwrap().as_bool(), Some(false));
    assert_eq!(st.get("answers").unwrap().members().iter().map(|(_, n)| n.as_u64().unwrap()).sum::<u64>(), 0);
    assert_eq!((num(&st, &["counters", "requests"]), num(&st, &["counters", "engine_runs"]), num(&st, &["cache", "writes"])), (0, 0, 0));
    assert_eq!(s.verdicts(&next).len(), lines);
    // A warm-up thread is told to end when its header is done and leaves the count when it has.
    wait_for("the warm-up threads to end", || num(&status(&next), &["workers"]) == 4);
    // Warming is no use either; a client's check is.
    assert_eq!(s.run(&[&s.file("f.lean", "import A\nimport B\nv\n")]), answered("f.lean", "import A\nimport B\nv\n"));
    next.flush();
    assert_eq!(warm_table(&s), [(ab.clone(), 4), (c.clone(), 2), (d, 1)]);
    stop(next);

    // "warm_headers" is how many; 0 is none, and nothing is noted then.
    s.cfg.warm_headers = 1;
    let engine = Arc::new(FakeEngine::default());
    let third = s.start(engine.clone());
    wait_for("the warm-up", || warm_status(&third, "done") == 1);
    assert_eq!(seen(&engine), [(WARM.to_string(), ab.clone())]);
    stop(third);
    s.cfg.warm_headers = 0;
    let engine = Arc::new(FakeEngine::default());
    let fourth = s.start(engine.clone());
    assert_eq!(s.run(&[&s.file("g.lean", "import G\n")]), answered("g.lean", "import G\n"));
    assert_eq!((seen(&engine).len(), warm_status(&fourth, "headers")), (1, 0));
    stop(fourth);
    assert_eq!(warm_table(&s).len(), 3);
}

#[test]
fn a_header_of_the_warm_up_never_has_a_clients_thread_and_ends_with_the_server() {
    let mut s = Scratch::new();
    s.cfg.warm_headers = 4;
    s.cfg.concurrency = 1;
    let first = s.start(Arc::new(FakeEngine::default()));
    for (name, text) in [("a.lean", "import A\nx\n"), ("b.lean", "import B\ny\n")] {
        assert_eq!(s.run(&[&s.file(name, text)]), answered(name, text));
    }
    stop(first);
    let lines = s.verdicts_on_disk().len();

    let engine = Arc::new(FakeEngine::default());
    engine.warm_ms.store(60_000, SeqCst);
    let next = s.start(engine.clone());
    wait_for("the first header to run", || running_files(&next) == [WARM]);
    assert_eq!(status(&next).get("warm").unwrap().get("running").unwrap().as_bool(), Some(true));
    // The one check thread is free for clients: their checks start and end while the header runs, and
    // two of them at once still run one after the other. Each runs long enough to be seen running.
    let c = s.file("c.lean", "sleep 2000\n");
    let d = s.file("d.lean", "sleep 2000\n-- d\n");
    let both = [s.spawn(&[&c]), s.spawn(&[&d])];
    wait_for("one to run and one to wait", || num(&status(&next), &["queued"]) == 1 && running_ids(&next).len() == 2);
    for (child, (name, text)) in both.into_iter().zip([("c.lean", "sleep 2000\n"), ("d.lean", "sleep 2000\n-- d\n")]) {
        assert_eq!(wait_out(child), answered(name, text));
    }
    assert_eq!((running_files(&next), warm_status(&next, "done"), warm_status(&next, "pending")), (vec![WARM.to_string()], 0, 2));
    assert_eq!(engine.max_active.load(SeqCst), 2);
    // The server stops; the header stops with it and the second one is not begun.
    stop(next);
    assert_eq!(seen(&engine).iter().filter(|(file, _)| file == WARM).count(), 1);
    assert_eq!(s.verdicts_on_disk().len(), lines + 2);
}

#[test]
fn nothing_is_warmed_while_the_machine_is_at_its_limit() {
    let mut s = Scratch::new();
    s.cfg.warm_headers = 4;
    let capacity = s.dir.join("capacity.json");
    s.cfg.capacity_file = Some(capacity.clone());
    s.cfg.capacity_poll_ms = 20;
    write_atomically(&capacity, "{\"level\": \"ok\"}");
    let first = s.start(Arc::new(FakeEngine::default()));
    for (name, text) in [("a.lean", "import A\nx\n"), ("b.lean", "import B\ny\n")] {
        assert_eq!(s.run(&[&s.file(name, text)]), answered(name, text));
    }
    stop(first);
    write_atomically(&capacity, "{\"level\": \"critical\"}");
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    wait_for("the warm-up to be given up", || warm_status(&next, "skipped") == 2);
    assert_eq!((engine.calls.load(SeqCst), warm_status(&next, "done"), warm_status(&next, "pending")), (0, 0, 0));
    stop(next);
    // The level turns critical while a header runs: it is cancelled like every check, and the rest is left.
    write_atomically(&capacity, "{\"level\": \"ok\"}");
    let engine = Arc::new(FakeEngine::default());
    engine.warm_ms.store(60_000, SeqCst);
    let third = s.start(engine.clone());
    // In the engine, not only handed to a check thread that a loaded machine has yet to run.
    wait_for("the first header to run", || running_files(&third) == [WARM] && engine.calls.load(SeqCst) == 1);
    write_atomically(&capacity, "{\"level\": \"critical\"}");
    wait_for("the warm-up to be given up", || warm_status(&third, "skipped") == 2);
    assert_eq!((engine.calls.load(SeqCst), warm_status(&third, "done")), (1, 0));
    stop(third);
}

#[test]
fn a_header_is_warmed_at_its_newest_place_of_use_whose_directories_are_all_there() {
    let mut s = Scratch::new();
    s.cfg.warm_headers = 4;
    let dir = |name: &str| {
        let d = s.dir.join(name);
        fs::create_dir_all(&d).unwrap();
        d.to_str().unwrap().to_string()
    };
    let (lib, one, two, there) = (dir("lib"), dir("overlay-1"), dir("overlay-2"), dir("there"));
    fs::create_dir_all(s.work().join("rel")).unwrap();
    let first = s.start(Arc::new(FakeEngine::default()));
    let check = |name: &str, text: &str, lean_path: &str, cwd: &str| {
        let file = s.work().join(s.file(name, text)).to_str().unwrap().to_string();
        let ran = Ran::from(s.client().current_dir(cwd).env("LEAN_PATH", lean_path).arg(&file).output().unwrap());
        assert_eq!(ran, verdict_of(&file, text, 0));
    };
    let work = s.work().to_str().unwrap().to_string();
    // One header through three search paths (the overlay directory of each check differs): one entry
    // with three uses and the places of all three. The search path is not a static root, so nothing
    // is known about what it holds.
    let over = "import Over\nimport Proj.Basic\n";
    check("a.lean", &format!("{over}a\n"), &format!("{one}:{lib}"), &work);
    check("b.lean", &format!("{over}b\n"), &lib, &work);
    check("c.lean", &format!("{over}c\n"), &format!("{two}:rel:{lib}"), &work);
    // Two uses of a header that the engine will answer with an error, from a directory that will be
    // gone; one of a header it will decline.
    check("d.lean", "import exit.3\nd\n", &format!("{lib}:{one}"), &there);
    check("e.lean", "import exit.3\ne\n", &format!("{lib}:{one}"), &there);
    check("f.lean", "import decline.gone\nf\n", &lib, &work);
    // Used only through a directory that will be gone.
    check("g.lean", "import Gone\ng\n", &two, &work);
    stop(first);
    // The two used once tie on their time when the writer notes both in the same millisecond.
    let mut table = warm_table(&s);
    table[2..].sort();
    assert_eq!(
        table,
        [(over.to_string(), 3), ("import exit.3\n".to_string(), 2), ("import Gone\n".to_string(), 1), ("import decline.gone\n".to_string(), 1)]
    );

    for gone in [&two, &there] {
        fs::remove_dir_all(gone).unwrap();
    }
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    wait_for("the warm-up", || warm_status(&next, "pending") == 0 && warm_status(&next, "headers") == 4);
    let store = s.cfg.store.to_str().unwrap().to_string();
    let seen = |header: &str, cwd: &str, lean_path: &str| [WARM.to_string(), header.to_string(), cwd.to_string(), lean_path.to_string()];
    assert_eq!(
        *engine.seen.lock().unwrap(),
        [
            // The last use's overlay directory is gone: not that search path in part ("unknown module
            // prefix"), the one before it, whole.
            seen(over, &work, &lib),
            // Its directory is gone: in one that exists.
            seen("import exit.3\n", &store, &format!("{lib}:{one}")),
            seen("import decline.gone\n", &work, &lib),
        ]
    );
    // An error and a decline are headers that were not warmed; the next one is tried all the same.
    // The header whose every place is gone is not run.
    assert_eq!((warm_status(&next, "done"), warm_status(&next, "skipped"), warm_status(&next, "gone")), (1, 3, 1));
    let st = status(&next);
    assert_eq!((num(&st, &["counters", "engine_runs"]), num(&st, &["counters", "errors"]), s.verdicts(&next).len()), (0, 0, 7));
    stop(next);
}

#[test]
fn a_restart_warms_the_headers_of_checks_whose_temporary_directory_is_gone() {
    let mut s = Scratch::new();
    s.cfg.warm_headers = 4;
    let lib = s.dir.join("lib");
    fs::create_dir_all(&lib).unwrap();
    let lib = lib.to_str().unwrap().to_string();
    let first = s.start(Arc::new(FakeEngine::default()));
    // Each check the way a swarm's agent runs it: from a directory of its own, with that directory's
    // build on the search path before the library, absolute and relative.
    let headers = ["import Mathlib\n", "import Mathlib.Data.Nat\nimport Mathlib.Tactic\n"];
    let mut temps = Vec::new();
    for (i, header) in headers.iter().enumerate() {
        for j in 0..2 {
            let tmp = s.dir.join(format!("agent-{i}-{j}"));
            fs::create_dir_all(tmp.join("build")).unwrap();
            let file = tmp.join("t.lean");
            let text = format!("{header}-- {i} {j}\n");
            fs::write(&file, &text).unwrap();
            let lean_path = format!("{}:build:{lib}", tmp.join("build").display());
            let file = file.to_str().unwrap();
            let ran = Ran::from(s.client().current_dir(&tmp).env("LEAN_PATH", &lean_path).arg(file).output().unwrap());
            assert_eq!(ran, verdict_of(file, &text, 0));
            temps.push(tmp);
        }
    }
    stop(first);
    for tmp in temps {
        fs::remove_dir_all(tmp).unwrap();
    }
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    wait_for("the warm-up", || warm_status(&next, "pending") == 0 && warm_status(&next, "headers") == 2);
    assert_eq!((warm_status(&next, "done"), warm_status(&next, "skipped"), warm_status(&next, "gone")), (2, 0, 0));
    // Replayed outside the directories that are gone, with the library that is still there.
    let store = s.cfg.store.to_str().unwrap().to_string();
    let mut seen = engine.seen.lock().unwrap().clone();
    seen.sort();
    let want: Vec<[String; 4]> = headers.iter().map(|h| [WARM.to_string(), h.to_string(), store.clone(), lib.clone()]).collect();
    assert_eq!(seen, want);
    stop(next);
}

fn quarantine_files(server: &leanfastd::Server) -> Vec<(String, String, u64)> {
    let st = status(server);
    let rows = st.get("quarantine").unwrap().get("files").unwrap().as_arr().unwrap();
    let text = |r: &Json, k: &str| r.get(k).unwrap().as_str().unwrap().to_string();
    rows.iter().map(|r| (text(r, "file"), text(r, "kind"), r.get("hits").unwrap().as_u64().unwrap())).collect()
}

#[test]
fn a_file_that_was_stopped_is_answered_killed_at_once_for_a_while() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000;
    s.cfg.memory_poll_ms = 20;
    s.cfg.timeout_s = 2.5; // long enough for the cancel below to come first on a loaded machine
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.shed_cooldown_ms = 0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    assert_eq!(status(&server).get("quarantine").unwrap().to_string(), r#"{"hours":24,"added":0,"hits":0,"files":[]}"#);
    let (big, slow, deaf) = ("sleep 60000 mem=5000 own=5000\n", "sleep 60000\n-- slow\n", "hang 1500\n");
    // Stopped for memory (over its own limit): quarantined. Stopped for time, and cancelled without
    // stopping: no quarantine (a timeout depends on what else ran; not stopping is the server's
    // failing, not the file's).
    assert_eq!(s.run(&[&s.file("big.lean", big)]), over_own_limit(0, 0));
    assert_eq!(s.run(&[&s.file("slow.lean", slow)]), killed(124, "killed: timeout after 2.5 s"));
    let child = s.spawn(&[&s.file("deaf.lean", deaf)]);
    wait_for("the check to run", || running_files(&server) == ["deaf.lean"]);
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(running_ids(&server)[0].0)).unwrap();
    assert_eq!(wait_out(child), killed(130, "killed: cancelled"));
    wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == 1);
    let none = |name: &str, kind: &str| (name.to_string(), kind.to_string(), 0);
    assert_eq!(quarantine_files(&server), [none("big.lean", "memory")]);
    // Their bytes are checked again as usual; the timed-out file's in the heavy lane.
    assert_eq!(s.run(&[&s.file("deaf2.lean", deaf)]), answered("deaf2.lean", deaf), "checked again, not refused");
    let child = s.spawn(&[&s.file("sub/slow2.lean", slow)]);
    wait_for("the timed-out file to run in the heavy lane", || num(&status(&server), &["memory", "lanes", "heavy"]) == 1);
    assert_eq!(Ran::from(child.wait_with_output().unwrap()), killed(124, "killed: timeout after 2.5 s"));

    // The same bytes, whatever the name and the rest of the request: "killed" at once with the stored
    // reason, no check.
    let calls = engine.calls.load(SeqCst);
    let lines = s.verdicts(&server).len();
    let memory = "killed: over the memory limit (this file was stopped for memory at 20";
    for (name, text, code, why) in [("big2.lean", big, 137, memory), ("big3.lean", big, 137, memory)] {
        let ran = Ran::from(s.client().env("LEAN_PATH", s.dir.join("another")).arg(s.file(name, text)).output().unwrap());
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(code), ""), "{name}");
        assert!(ran.stderr.starts_with(&format!("leanfast: {why}")), "{ran:?}");
    }
    let v = s.verdicts(&server);
    let reasons: Vec<&str> = v[lines..].iter().map(|l| l.get("reason").unwrap().as_str().unwrap()).collect();
    assert!(reasons[0].starts_with(memory) && reasons[0].ends_with("Z (the engine's figure 0 MB, its own threads touched 0 MB))"), "{reasons:?}");
    assert_eq!((reasons[1], paths(&v[lines..])), (reasons[0], ["memory", "memory"].map(String::from).to_vec()));
    let events: Vec<String> = v[lines..].iter().map(|l| l.get("events").unwrap().to_string()).collect();
    assert_eq!(events[0], r#"["quarantine_hit","memory_killed","server_killed"]"#);
    // Other bytes are checked.
    assert_eq!(s.run(&[&s.file("fine.lean", "sleep 1\n")]), answered("fine.lean", "sleep 1\n"));
    let st = status(&server);
    assert_eq!((num(&st, &["quarantine", "added"]), num(&st, &["quarantine", "hits"]), engine.calls.load(SeqCst)), (1, 2, calls + 1));
    assert_eq!(quarantine_files(&server).iter().map(|f| f.2).collect::<Vec<_>>(), [2]);
    stop(server);

    // The next server knows them from STORE/quarantine.json.
    let engine = Arc::new(FakeEngine::default());
    let next = s.start(engine.clone());
    assert_eq!(quarantine_files(&next), [none("big.lean", "memory")]);
    let hit = s.run(&["big.lean"]);
    assert!(hit.code == Some(137) && hit.stderr.starts_with(&format!("leanfast: {memory}")), "{hit:?}");
    assert_eq!((engine.calls.load(SeqCst), num(&status(&next), &["quarantine", "added"])), (0, 0));
    // Cleared, a file is checked again.
    assert_eq!(leanfastd::control::text(&s.cfg.socket, &Request::QuarantineClear).unwrap(), r#"{"cleared":1}"#);
    assert!(quarantine_files(&next).is_empty());
    assert_eq!(s.run(&["slow.lean"]), killed(124, "killed: timeout after 2.5 s"));
    assert_eq!((engine.calls.load(SeqCst), quarantine_files(&next)), (1, vec![]));
    stop(next);
    let on_disk = leanfastd::quarantine::Table::load(&s.cfg.store.join("quarantine.json"), 24.0, lf_core::platform::now_ms());
    assert_eq!(on_disk.to_json(lf_core::platform::now_ms(), false).get("files").unwrap().as_arr().unwrap().len(), 0);
}

#[test]
fn the_quarantine_ends_after_its_hours_and_no_hours_is_no_quarantine() {
    for hours in [2.0 / 3600.0, 0.0] {
        let mut s = Scratch::new();
        s.cfg.memory_answer = MemoryAnswer::Killed;
        s.cfg.memory_check_bytes = 1000;
        s.cfg.memory_poll_ms = 20;
        s.cfg.shed_cooldown_ms = 0;
        s.cfg.quarantine_hours = hours;
        let engine = Arc::new(FakeEngine::default());
        let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
        let f = s.file("big.lean", "sleep 60000 mem=5000 own=5000\n");
        let timeout = over_own_limit(0, 0);
        assert_eq!(s.run(&[&f]), timeout);
        let stopped = Instant::now();
        if hours > 0.0 {
            let hit = s.run(&[&f]);
            assert!(hit.code == Some(137) && hit.stderr.starts_with("leanfast: killed: over the memory limit (this file was stopped for memory at "), "{hit:?}");
            assert!(stopped.elapsed() < Duration::from_secs(2), "the test was too slow to see the quarantine");
            thread::sleep(Duration::from_millis(2100).saturating_sub(stopped.elapsed()));
        }
        assert_eq!(s.run(&[&f]), timeout);
        assert_eq!(engine.calls.load(SeqCst), 2);
        let added = num(&status(&server), &["quarantine", "added"]);
        stop(server);
        assert_eq!((added, s.cfg.store.join("quarantine.json").exists()), if hours > 0.0 { (2, true) } else { (0, false) });
    }
}

#[test]
fn machine_capacity_level_is_obeyed() {
    let mut s = Scratch::new();
    let capacity = s.dir.join("capacity.json");
    s.cfg.capacity_file = Some(capacity.clone());
    s.cfg.capacity_poll_ms = 20;
    s.cfg.concurrency = 2;
    let level = |server: &leanfastd::Server, l: &str| {
        write_atomically(&capacity, &format!("{{\"level\": \"{l}\", \"load\": 3.5}}"));
        wait_for("the level to be read", || status(server).get("capacity").unwrap().get("level").unwrap().as_str() == Some(l));
    };
    write_atomically(&capacity, "{\"level\": \"ok\"}");
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 60000\n-- b\n");
    let c = s.file("c.lean", "sleep 50\n-- c\n");

    // A level that is neither "high" nor "critical" restricts nothing.
    level(&server, "warn");
    let first = s.spawn(&[&a]);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);

    // "high": what runs keeps running, nothing new starts although a slot is free.
    level(&server, "high");
    let second = s.spawn(&[&b]);
    wait_for("b to queue", || num(&status(&server), &["queued"]) == 1);
    thread::sleep(Duration::from_millis(150));
    let st = status(&server);
    assert_eq!(st.get("admission").unwrap().as_str(), Some("capacity"));
    assert_eq!(running_files(&server), ["a.lean"]);
    assert_eq!(engine.calls.load(SeqCst), 1);

    // "critical": everything is cancelled, running or queued, and so is whatever arrives meanwhile.
    level(&server, "critical");
    assert_eq!(Ran::from(first.wait_with_output().unwrap()), killed(137, "killed: machine capacity critical"));
    assert_eq!(Ran::from(second.wait_with_output().unwrap()), killed(137, "killed: machine capacity critical"));
    assert_eq!(s.run(&[&c]), killed(137, "killed: machine capacity critical"));
    assert_eq!(engine.calls.load(SeqCst), 1, "nothing started above \"high\"");
    level(&server, "ok");
    assert_eq!(s.run(&[&c]), verdict_of("c.lean", "sleep 50\n-- c\n", 0));

    // A capacity file that disappears does not stop the service.
    fs::remove_file(&capacity).unwrap();
    wait_for("the missing file to be noticed", || {
        status(&server).get("capacity").unwrap().get("level").unwrap().as_str() == Some("unreadable")
    });
    let d = s.file("d.lean", "x\n");
    assert_eq!(s.run(&[&d]), verdict_of("d.lean", "x\n", 0));
    let st = status(&server);
    assert_eq!(num(&st, &["capacity", "kills"]), 3);
    assert!(num(&st, &["capacity", "read_errors"]) >= 1);
    assert_eq!(paths(&s.verdicts(&server)), ["capacity", "capacity", "capacity", "engine", "engine"]);
    stop(server);
}

/// With `capacity_hold_high` off, level "high" lets new checks start (whoever calls the client has
/// decided that they may); "critical" still cancels everything.
#[test]
fn capacity_high_does_not_hold_when_switched_off() {
    let mut s = Scratch::new();
    let capacity = s.dir.join("capacity.json");
    s.cfg.capacity_file = Some(capacity.clone());
    s.cfg.capacity_poll_ms = 20;
    s.cfg.capacity_hold_high = false;
    s.cfg.concurrency = 2;
    let level = |server: &leanfastd::Server, l: &str| {
        write_atomically(&capacity, &format!("{{\"level\": \"{l}\"}}"));
        wait_for("the level to be read", || status(server).get("capacity").unwrap().get("level").unwrap().as_str() == Some(l));
    };
    write_atomically(&capacity, "{\"level\": \"high\"}");
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    level(&server, "high");
    assert_eq!(status(&server).get("admission").unwrap().as_str(), Some("open"));
    let a = s.file("a.lean", "sleep 60000\n-- a\n");
    let b = s.file("b.lean", "sleep 50\n-- b\n");
    let first = s.spawn(&[&a]);
    wait_for("a to start at \"high\"", || running_files(&server) == ["a.lean"]);
    assert_eq!(s.run(&[&b]), verdict_of("b.lean", "sleep 50\n-- b\n", 0));
    level(&server, "critical");
    assert_eq!(Ran::from(first.wait_with_output().unwrap()), killed(137, "killed: machine capacity critical"));
    assert_eq!(status(&server).get("admission").unwrap().as_str(), Some("capacity"));
    stop(server);
}

#[test]
fn spool_transport() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let text = "exit 1\n";
    let f = s.file("a.lean", text);
    let spool = s.cfg.spool.clone().unwrap();
    let run = |transport: &str, socket: Option<&std::path::Path>| {
        let mut c = s.client();
        c.env("LEANFAST_TRANSPORT", transport).env("LEANFAST_SPOOL", &spool).arg(&f);
        match socket {
            Some(p) => c.env("LEANFAST_SOCKET", p),
            None => c.env_remove("LEANFAST_SOCKET"),
        };
        Ran::from(c.output().unwrap())
    };
    assert_eq!(run("spool", None), verdict_of("a.lean", text, 1));
    assert_eq!(run("spool", None), verdict_of("a.lean", text, 1));
    assert_eq!(engine.calls.load(SeqCst), 1);
    // "auto" with a socket that cannot be used falls through to the spool.
    assert_eq!(run("auto", Some(&s.dir.join("no-such-socket"))), verdict_of("a.lean", text, 1));
    assert_eq!(run("auto", None), verdict_of("a.lean", text, 1));
    // "socket" does not.
    let gone = |at: String| killed(75, &format!("no verdict: the server at {at} did not answer within 0 s"));
    assert_eq!(run("socket", Some(&s.dir.join("no-such-socket"))), gone(s.dir.join("no-such-socket").display().to_string()));
    let v = s.verdicts(&server);
    let via: Vec<&str> = v.iter().map(|x| x.get("via").unwrap().as_str().unwrap()).collect();
    assert_eq!(via, ["spool", "spool", "spool", "spool"]);
    assert_eq!(paths(&v), ["engine", "cache", "cache", "cache"]);
    // Nothing is left behind in the spool.
    assert_eq!(fs::read_dir(spool.join("req")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(spool.join("rep")).unwrap().count(), 0);
    // A spool client that is killed: the server finds its process gone and cancels the check.
    let slow = s.file("slow.lean", "sleep 60000\n");
    let mut c = s.client();
    c.env("LEANFAST_TRANSPORT", "spool").env("LEANFAST_SPOOL", &spool).env_remove("LEANFAST_SOCKET").arg(&slow);
    let mut child = c.spawn().unwrap();
    wait_for("the check to start", || running_ids(&server).len() == 1);
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("the engine to be cancelled", || engine.cancels_seen.load(SeqCst) == 1);
    wait_for("the worker to be free", || num(&status(&server), &["running"]) == 0);
    stop(server);
    // With the server gone, a spool client must not wait for an answer.
    let t0 = Instant::now();
    assert_eq!(run("spool", None), gone(format!("spool {}", spool.display())));
    assert!(t0.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_silent_server_is_abandoned_after_the_stall_limit() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    // A listener that reads the request and then says nothing.
    let l = std::os::unix::net::UnixListener::bind(&s.cfg.socket).unwrap();
    let h = thread::spawn(move || {
        let (c, _) = l.accept().unwrap();
        thread::sleep(Duration::from_millis(5000));
        drop(c);
    });
    let mut c = s.client();
    c.env("LEANFAST_STALL_MS", "300").arg(&f);
    let t0 = Instant::now();
    assert_eq!(Ran::from(c.output().unwrap()), s.no_server(0));
    // Well before the listener lets go, even when a loaded machine is slow to start the client.
    assert!(t0.elapsed() < Duration::from_millis(4000));
    h.join().unwrap();

    // A real server keeps a slow check's client alive with heartbeats well past the stall limit. A
    // request thread looks every 200 ms, so a heartbeat of 100 ms comes about every 200 ms; the
    // stall limit is several of those, as the defaults' 15 s is of their 1 s.
    let mut s = Scratch::new();
    s.cfg.heartbeat_ms = 100;
    let server = s.start(Arc::new(FakeEngine::default()));
    let g = s.file("slow.lean", "sleep 4000\n");
    let mut c = s.client();
    c.env("LEANFAST_STALL_MS", "1500").arg(&g);
    assert_eq!(Ran::from(c.output().unwrap()), verdict_of("slow.lean", "sleep 4000\n", 0));
    stop(server);
}

/// A client that asks (`proto::BEATS_ENV`) is told when its check runs: heartbeats while it is queued,
/// `Response::Running` from when it starts (over the spool, `rep/NAME.run`), so that only an end of the
/// server while it ran counts against the request. One that does not ask gets heartbeats only.
#[test]
fn the_server_says_when_a_queued_check_starts_to_run() {
    use std::io::{Read, Write};
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.heartbeat_ms = 100;
    let server = s.start(Arc::new(FakeEngine::default()));
    let a = s.file("a.lean", "sleep 1500\n");
    let first = s.spawn(&[&a]);
    wait_for("a to start", || running_ids(&server).len() == 1);
    let msg = |text: &str, beats: bool| {
        let mut env = vec![];
        if beats {
            env.push((lf_core::proto::BEATS_ENV.to_string(), "1".to_string()));
        }
        lf_core::proto::CheckMsg { argv: vec!["b.lean".into()], cwd: s.dir.display().to_string(), env, main_module: None, contents: text.as_bytes().to_vec() }
    };
    // what a request was sent, in order, up to its answer: H(eartbeat), R(unning), V(erdict)
    let frames = |beats: bool, text: &str| {
        let mut c = std::os::unix::net::UnixStream::connect(&s.cfg.socket).unwrap();
        c.write_all(&Request::Check(msg(text, beats)).encode()).unwrap();
        let mut seen = String::new();
        loop {
            let p = lf_core::proto::read_frame(&mut c, lf_core::proto::RESPONSE_MAGIC).unwrap();
            match Response::decode(&p).unwrap() {
                Response::Heartbeat => seen.push('H'),
                Response::Running => seen.push('R'),
                Response::Verdict { .. } => return seen + "V",
                r => panic!("{r:?}"),
            }
        }
    };
    let told = frames(true, "sleep 800\n-- b\n");
    assert!(told.starts_with('H') && told.ends_with("RV") && !told.contains("RH") && told.matches('R').count() >= 2, "{told}");
    assert_eq!(Ran::from(first.wait_with_output().unwrap()).code, Some(0));
    // a client that did not ask (another file: the first is in the store now)
    let a = s.file("a2.lean", "sleep 1500\n-- 2\n");
    let first = s.spawn(&[&a]);
    wait_for("a to start", || running_ids(&server).len() == 1);
    let untold = frames(false, "sleep 800\n-- c\n");
    assert!(untold.chars().all(|c| c == 'H' || c == 'V') && untold.len() > 3, "{untold}");
    assert_eq!(Ran::from(first.wait_with_output().unwrap()).code, Some(0));

    // over the spool: the marker appears once the check runs, not while it is queued
    let spool = s.cfg.spool.clone().unwrap();
    let a = s.file("a3.lean", "sleep 1500\n-- 3\n");
    let first = s.spawn(&[&a]);
    wait_for("a to start", || running_ids(&server).len() == 1);
    let name = format!("{}-beats", std::process::id());
    let (req, rep, run) = (spool.join("req").join(format!("{name}.req")), spool.join("rep").join(format!("{name}.rep")), spool.join("rep").join(format!("{name}.run")));
    fs::write(spool.join("req").join("x.tmp"), Request::Check(msg("sleep 800\n-- d\n", true)).encode()).unwrap();
    fs::rename(spool.join("req").join("x.tmp"), &req).unwrap();
    wait_for("the request to queue", || num(&status(&server), &["queued"]) == 1);
    thread::sleep(Duration::from_millis(400));
    assert!(!run.exists());
    wait_for("the check to run", || run.exists());
    assert!(!rep.exists());
    wait_for("the answer", || rep.exists());
    let mut v = vec![];
    fs::File::open(&rep).unwrap().read_to_end(&mut v).unwrap();
    assert!(matches!(Response::decode(lf_core::proto::unframe(&v, lf_core::proto::RESPONSE_MAGIC).unwrap()).unwrap(), Response::Verdict { exit_code: 0, .. }));
    let _ = (fs::remove_file(&rep), fs::remove_file(&run));
    assert_eq!(Ran::from(first.wait_with_output().unwrap()).code, Some(0));
    stop(server);
}

#[test]
fn shutdown_tells_waiting_clients_to_send_their_requests_again() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let a = s.file("run.lean", "sleep 60000\n");
    let b = s.file("queued.lean", "sleep 60000\n-- queued\n");
    let running = s.spawn(&[&a]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    let queued = s.patient_client(10_000).arg(&b).spawn().unwrap();
    wait_for("the second request to queue", || num(&status(&server), &["queued"]) == 1);
    let reply = leanfastd::control::text(&s.cfg.socket, &Request::Shutdown).unwrap();
    assert!(reply.contains("shutdown"));
    // A client that does not wait gives up at once; one that does is answered by the next server.
    assert_eq!(Ran::from(running.wait_with_output().unwrap()), s.no_server(0));
    server.join();
    assert!(!s.cfg.socket.exists());
    assert_eq!(s.run(&[&a]), s.no_server(0));
    let v = s.verdicts_on_disk();
    assert!(paths(&v).iter().all(|p| p == "retry"), "{v:?}");
    assert_eq!(files_with(&v, "retry"), ["queued.lean", "run.lean"], "{v:?}");
    let next = s.start(Arc::new(FakeEngine::quick()));
    assert_eq!(wait_out(queued), answered("queued.lean", "sleep 60000\n-- queued\n"));
    stop(next);
}

#[test]
fn module_name_follows_the_working_directory() {
    // The client computes the main module name as stock does; the fake engine cannot show it, so the
    // observable part here is the identity: the same bytes and name from another directory, or a file
    // inside versus outside the working directory, are different requests.
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    s.file("sub/.hidden/m.lean", "x\n");
    let outside = s.dir.join("outside.lean");
    fs::write(&outside, "x\n").unwrap();
    assert_eq!(s.run(&["sub/.hidden/m.lean"]).code, Some(0));
    assert_eq!(s.run(&[outside.to_str().unwrap()]).code, Some(0));
    let inside_abs = s.work().join("sub/.hidden/m.lean");
    assert_eq!(s.run(&[inside_abs.to_str().unwrap()]).code, Some(0));
    assert_eq!(engine.calls.load(SeqCst), 3);
    stop(server);
}

#[test]
fn stock_engine_declines_stderr_output_and_applies_the_thread_budget() {
    // The stand-in for stock Lean shows the thread count it was given, and writes to stderr for files
    // named noisy*: what stock writes to stderr cannot be replayed in order with stdout, so such a
    // check is declined, twice: the file cannot be checked.
    let mut s = Scratch::new();
    let script = "#!/bin/sh\ncase \"$1\" in noisy*) echo \"out $1\"; echo \"err $1\" >&2; exit 3;; esac\n\
                  echo \"threads=$LEAN_NUM_THREADS file=$1\"\nexit 1\n";
    fs::write(&s.cfg.stock_lean, script).unwrap();
    s.cfg.thread_budget = 9;
    s.cfg.concurrency = 4;
    let engine = leanfastd::engines::StockEngine::new(&s.cfg.stock_lean).threads_per_check(s.cfg.threads_per_check());
    let server = s.start(Arc::new(engine));
    let f = s.file("a.lean", "x\n");
    let want = Ran { stdout: "threads=2 file=a.lean\n".into(), stderr: String::new(), code: Some(1) };
    assert_eq!(s.run(&[&f]), want);
    // The client's own thread count is neither passed on nor part of the identity.
    let mut c = s.client();
    c.env("LEAN_NUM_THREADS", "16").arg(&f);
    assert_eq!(Ran::from(c.output().unwrap()), want);

    let n = s.file("noisy.lean", "x\n");
    for _ in 0..2 {
        let ran = s.run(&[&n]);
        assert!(ran.code == Some(70) && ran.stderr.starts_with("leanfast: internal error: the engine declined: "), "{ran:?}");
    }
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "rerun", "error", "rerun", "error"]);
    assert!(v[2].get("stats").unwrap().get("declined").unwrap().as_str().unwrap().contains("stderr"));
    // Run by the stock engine itself, which is what it is for; no client ran it.
    fs::remove_file(s.dir.join("stock-ran")).ok();
    stop(server);
}

const BLOCK: u64 = 4096;
const DAY: Duration = Duration::from_secs(86_400);

fn object_of(s: &Scratch, verdict: &Json) -> std::path::PathBuf {
    let key = verdict.get("key").unwrap().as_str().unwrap();
    s.cfg.store.join("objects").join(&key[..2]).join(&key[2..4]).join(key)
}

#[test]
fn what_was_not_used_for_a_week_is_deleted() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let a = s.file("a.lean", "old\n");
    let b = s.file("b.lean", "recent\n");
    s.run(&[&a]);
    s.run(&[&b]);
    let v = s.verdicts(&server);
    let (obj_a, obj_b) = (object_of(&s, &v[0]), object_of(&s, &v[1]));
    stop(server);

    // Eight days pass for one entry and six for the other; the engine has files of both ages too.
    backdate(&obj_a, 8 * DAY);
    backdate(&obj_b, 6 * DAY);
    let old = command_file(&s.cfg.store, "ab/0123456789abcdef0123456789abcdef", 8 * DAY);
    let old_facts = command_file(&s.cfg.store, "ab/0123456789abcdef0123456789abcdef.facts", 9 * DAY);
    let recent = command_file(&s.cfg.store, "cd/00112233445566778899aabbccddeeff", 6 * DAY);
    let fresh = command_file(&s.cfg.store, "cd/ffeeddccbbaa99887766554433221100", Duration::ZERO);
    let server = s.start(engine.clone());
    wait_for("the janitor's first walk", || num(&status(&server), &["janitor", "walks"]) >= 1);
    let st = status(&server);
    assert_eq!(num(&st, &["cache", "expired"]), 1);
    assert_eq!(num(&st, &["cache", "entries"]), 1);
    assert_eq!((num(&st, &["janitor", "expired"]), num(&st, &["janitor", "files"]), num(&st, &["janitor", "bytes"])), (2, 2, 2 * BLOCK));
    assert_eq!(num(&st, &["cache", "store_bytes"]), 3 * BLOCK);
    assert_eq!(st.get("janitor").unwrap().get("walking").unwrap().as_bool(), Some(false));
    assert!(st.get("janitor").unwrap().get("last_walk_age_s").unwrap().as_f64().is_some());
    assert_eq!((obj_a.exists(), obj_b.exists()), (false, true));
    assert_eq!((old.exists(), old_facts.exists(), recent.exists(), fresh.exists()), (false, false, true, true));

    // The expired result is computed again; the other is still a hit.
    assert_eq!(engine.calls.load(SeqCst), 2);
    assert_eq!(s.run(&[&a]), verdict_of("a.lean", "old\n", 0));
    assert_eq!(s.run(&[&b]), verdict_of("b.lean", "recent\n", 0));
    assert_eq!(engine.calls.load(SeqCst), 3);
    stop(server);

    // With the limit switched off nothing expires, however old.
    let mut s2 = Scratch::new();
    s2.cfg.store_max_age_ms = 0;
    let ancient = command_file(&s2.cfg.store, "ab/0123456789abcdef0123456789abcdef", 400 * DAY);
    let server = s2.start(Arc::new(FakeEngine::default()));
    wait_for("the janitor's first walk", || num(&status(&server), &["janitor", "walks"]) >= 1);
    assert!(ancient.exists());
    assert_eq!(num(&status(&server), &["janitor", "expired"]), 0);
    stop(server);
}

#[test]
fn a_result_in_use_does_not_expire_and_the_janitor_walks_periodically() {
    let mut s = Scratch::new();
    // Long beside the gaps between uses, which a loaded machine stretches to a second or more.
    s.cfg.store_max_age_ms = 4000;
    s.cfg.store_janitor_period_ms = 100;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let used = s.file("used.lean", "u\n");
    let idle = s.file("idle.lean", "i\n");
    s.run(&[&used]);
    s.run(&[&idle]);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(5000) {
        assert_eq!(s.run(&[&used]), verdict_of("used.lean", "u\n", 0));
        thread::sleep(Duration::from_millis(100));
    }
    wait_for("the idle entry to expire", || num(&status(&server), &["cache", "expired"]) == 1);
    let st = status(&server);
    assert_eq!(num(&st, &["cache", "entries"]), 1);
    assert!(num(&st, &["janitor", "walks"]) >= 10, "{st}");
    assert_eq!(engine.calls.load(SeqCst), 2, "every repeat of the used file was a hit");
    stop(server);
}

#[test]
fn one_budget_for_the_result_cache_and_the_engine_files() {
    let mut s = Scratch::new();
    s.cfg.store_max_age_ms = 0;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let names: Vec<String> = (0..4).map(|i| s.file(&format!("r{i}.lean"), &format!("-- {i}\n"))).collect();
    for n in &names {
        s.run(&[n]);
    }
    let v = s.verdicts(&server);
    let objs: Vec<_> = v.iter().map(|x| object_of(&s, x)).collect();
    stop(server);
    // Four results last used 2, 4, 6 and 8 hours ago; eight engine files 1, 3, ..., 15 hours old; one
    // engine file written just now.
    let hour = Duration::from_secs(3600);
    for (i, o) in objs.iter().enumerate() {
        backdate(o, 2 * (i as u32 + 1) * hour);
    }
    let files: Vec<_> = (0..8u32).map(|i| command_file(&s.cfg.store, &format!("{i:02x}/{:032x}", i), (2 * i + 1) * hour)).collect();
    let young = command_file(&s.cfg.store, "ff/00000000000000000000000000000000", Duration::ZERO);

    // Thirteen blocks, room for ten: the store goes down to nine, oldest first across both parts.
    s.cfg.store_cap_bytes = 10 * BLOCK;
    let server = s.start(engine.clone());
    wait_for("the eviction", || {
        let st = status(&server);
        num(&st, &["janitor", "walks"]) >= 2 && !st.get("janitor").unwrap().get("walking").unwrap().as_bool().unwrap()
    });
    let st = status(&server);
    assert_eq!(num(&st, &["cache", "store_bytes"]), 9 * BLOCK, "{st}");
    assert_eq!(num(&st, &["cache", "budget_bytes"]), 10 * BLOCK);
    assert_eq!(num(&st, &["janitor", "over_budget"]), 1);
    // By age in hours: 15, 13, 11, 9 (files), 8 (result), 7, ...: the four oldest go.
    assert_eq!((num(&st, &["janitor", "evicted"]), num(&st, &["cache", "evictions"])), (4, 0));
    assert_eq!(files.iter().map(|f| f.exists()).collect::<Vec<_>>(), [true, true, true, true, false, false, false, false]);
    assert!(objs.iter().all(|o| o.exists()));
    assert!(young.exists(), "a file younger than the minimum age is never deleted");

    // A new result that takes the store over its budget again is noticed within a second or so, and
    // this time the oldest thing is a result.
    let extra: Vec<String> = (0..2).map(|i| s.file(&format!("x{i}.lean"), &format!("-- x{i}\n"))).collect();
    for n in &extra {
        s.run(&[n]);
    }
    wait_for("the second eviction", || num(&status(&server), &["janitor", "over_budget"]) == 2);
    wait_for("the walk to end", || !status(&server).get("janitor").unwrap().get("walking").unwrap().as_bool().unwrap());
    let st = status(&server);
    assert_eq!(num(&st, &["cache", "store_bytes"]), 9 * BLOCK, "{st}");
    assert_eq!((objs[3].exists(), objs[2].exists(), files[3].exists()), (false, true, false));
    stop(server);
}

#[test]
fn a_disk_warning_stops_cache_writes_and_halves_the_store() {
    let mut s = Scratch::new();
    let capacity = s.dir.join("capacity.json");
    s.cfg.capacity_file = Some(capacity.clone());
    s.cfg.capacity_poll_ms = 20;
    s.cfg.store_max_age_ms = 0;
    write_atomically(&capacity, "{\"level\": \"ok\"}");
    let engine = Arc::new(FakeEngine::default());
    let hour = Duration::from_secs(3600);
    let files: Vec<_> = (0..4u32).map(|i| command_file(&s.cfg.store, &format!("{i:02x}/{:032x}", i), (i + 1) * hour)).collect();
    let server = s.start(engine.clone());
    let names: Vec<String> = (0..4).map(|i| s.file(&format!("r{i}.lean"), &format!("-- {i}\n"))).collect();
    for n in &names {
        s.run(&[n]);
    }
    server.flush();
    wait_for("the first walk", || num(&status(&server), &["janitor", "walks"]) >= 1);
    let st = status(&server);
    // No "disk_level" member means "ok".
    assert_eq!(st.get("capacity").unwrap().get("disk_level").unwrap().as_str(), Some("ok"));
    assert_eq!(st.get("cache").unwrap().get("writes_paused").unwrap().as_bool(), Some(false));
    assert_eq!(num(&st, &["cache", "store_bytes"]), 8 * BLOCK);

    let disk = |level: &str| {
        write_atomically(&capacity, &format!("{{\"level\": \"ok\", \"disk_level\": \"{level}\"}}"));
        wait_for("the disk level to be read", || {
            status(&server).get("capacity").unwrap().get("disk_level").unwrap().as_str() == Some(level)
        });
    };
    disk("warn");
    wait_for("the store to be halved", || num(&status(&server), &["cache", "store_bytes"]) == 4 * BLOCK);
    let st = status(&server);
    assert_eq!(st.get("cache").unwrap().get("writes_paused").unwrap().as_bool(), Some(true));
    assert_eq!(engine.store_paused.load(SeqCst), 1, "the engine is told too");
    // The oldest half went: the four engine files (hours old), not the results (seconds old).
    assert!(files.iter().all(|f| !f.exists()));
    assert_eq!(num(&st, &["cache", "entries"]), 4);
    // Checks are still answered, and what is stored is still used; nothing new is stored.
    assert_eq!(s.run(&[&names[0]]), verdict_of("r0.lean", "-- 0\n", 0));
    assert_eq!(engine.calls.load(SeqCst), 4);
    let n = s.file("new.lean", "n\n");
    assert_eq!(s.run(&[&n]), verdict_of("new.lean", "n\n", 0));
    server.flush();
    assert_eq!(s.run(&[&n]), verdict_of("new.lean", "n\n", 0));
    server.flush();
    assert_eq!(engine.calls.load(SeqCst), 6);
    let st = status(&server);
    assert_eq!((num(&st, &["cache", "writes_skipped"]), num(&st, &["cache", "entries"])), (2, 4));
    // Another level that is not "ok" changes nothing; the half is not halved again.
    disk("critical");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(num(&status(&server), &["cache", "store_bytes"]), 4 * BLOCK);
    assert_eq!(engine.store_paused.load(SeqCst), 1);

    disk("ok");
    wait_for("writes to resume", || status(&server).get("cache").unwrap().get("writes_paused").unwrap().as_bool() == Some(false));
    assert_eq!(engine.store_paused.load(SeqCst), 2);
    assert_eq!(s.run(&[&n]), verdict_of("new.lean", "n\n", 0));
    assert_eq!(s.run(&[&n]), verdict_of("new.lean", "n\n", 0));
    assert_eq!(engine.calls.load(SeqCst), 7);
    stop(server);
}

#[test]
fn status_carries_the_thread_counters_of_a_watched_engine() {
    // A host wraps its in-process engine in the watchdog's wrapper: `status` then shows the threads the
    // engine stopped by force or gave up on, and checks pass through.
    use leanfastd::watchdog::{watch_with, Settings, Vitals};
    #[derive(Default)]
    struct Counts {
        killed: AtomicU64,
        abandoned: AtomicU64,
    }
    impl Vitals for Counts {
        fn healthy(&self, _timeout: Duration) -> bool {
            true
        }
        fn import_lock_held(&self) -> Option<Duration> {
            Some(Duration::from_millis(1500))
        }
        fn killed_threads(&self) -> u64 {
            self.killed.load(SeqCst)
        }
        fn abandoned_threads(&self) -> u64 {
            self.abandoned.load(SeqCst)
        }
    }
    let s = Scratch::new();
    let counts = Arc::new(Counts::default());
    let fake = Arc::new(FakeEngine::default());
    let settings = Settings { period: Duration::ZERO, ..Settings::from_config(&s.cfg) };
    let server = s.start(watch_with(fake.clone(), counts.clone(), settings, Box::new(|_| {})));
    counts.killed.store(2, SeqCst);
    counts.abandoned.store(1, SeqCst);
    let f = s.file("a.lean", "x\n");
    assert_eq!(s.run(&[&f]), verdict_of("a.lean", "x\n", 0));
    assert_eq!(fake.calls.load(SeqCst), 1);
    let st = status(&server);
    assert_eq!(num(&st, &["engine", "killed_threads"]), 2);
    assert_eq!(num(&st, &["engine", "abandoned_threads"]), 1);
    assert_eq!(num(&st, &["engine", "header_pass_ms"]), 1500);
    assert_eq!(num(&st, &["engine", "checks_running"]), 0);
    assert_eq!(num(&st, &["engine", "own", "kills"]), 0);
    stop(server);
}

#[test]
fn status_carries_the_engines_own_figures() {
    let s = Scratch::new();
    let server = s.start(Arc::new(FakeEngine::default()));
    assert_eq!(num(&status(&server), &["engine", "kills"]), 0);
    stop(server);
}

/// The members of a JSON object, in order.
fn members(j: &Json) -> Vec<String> {
    match j {
        Json::Obj(m) => m.iter().map(|(k, _)| k.clone()).collect(),
        _ => panic!("not an object: {j}"),
    }
}

fn parts_sum(j: &Json) -> f64 {
    match j {
        Json::Obj(m) => m.iter().map(|(_, v)| v.as_f64().unwrap()).sum(),
        _ => panic!("not an object: {j}"),
    }
}

fn ms_of(j: &Json, path: &[&str]) -> f64 {
    let mut cur = j;
    for p in path {
        cur = cur.get(p).unwrap_or_else(|| panic!("no {p} in {j}"));
    }
    cur.as_f64().unwrap_or_else(|| panic!("{path:?} is not a number in {j}"))
}

#[test]
fn the_verdict_line_says_why_a_check_waited_in_the_queue() {
    let mut s = Scratch::new();
    let capacity = s.dir.join("capacity.json");
    s.cfg.capacity_file = Some(capacity.clone());
    s.cfg.capacity_poll_ms = 20;
    s.cfg.capacity_hold_high = true;
    s.cfg.concurrency = 1;
    let level = |server: &leanfastd::Server, l: &str| {
        write_atomically(&capacity, &format!("{{\"level\": \"{l}\"}}"));
        wait_for("the level to be read", || status(server).get("capacity").unwrap().get("level").unwrap().as_str() == Some(l));
    };
    write_atomically(&capacity, "{\"level\": \"ok\"}");
    let server = s.start(Arc::new(FakeEngine::default()));
    let waiting_for = |server: &leanfastd::Server| {
        let st = status(server);
        let checks = st.get("checks").unwrap().as_arr().unwrap();
        checks.iter().filter_map(|c| c.get("waiting_for").and_then(Json::as_str).map(str::to_string)).collect::<Vec<_>>()
    };
    // Runs until it is cancelled below: on a loaded machine the steps before take seconds.
    let first = s.spawn(&[&s.file("a.lean", "sleep 60000\n")]);
    wait_for("a to start", || running_files(&server) == ["a.lean"]);

    // Held for the capacity level while the thread is busy anyway, then for the thread alone.
    level(&server, "high");
    let spawned = Instant::now();
    let second = s.spawn(&[&s.file("b.lean", "sleep 1\n")]);
    wait_for("b to queue", || waiting_for(&server) == ["capacity"]);
    let queued = Instant::now();
    thread::sleep(Duration::from_millis(400));
    let lowered = Instant::now();
    level(&server, "ok");
    let seen = Instant::now();
    assert_eq!(waiting_for(&server), ["slot"]);
    assert_eq!(running_files(&server), ["a.lean"]);
    thread::sleep(Duration::from_millis(200));
    let a_id = status(&server).get("checks").unwrap().as_arr().unwrap().iter().find(|c| c.get("file").unwrap().as_str() == Some("a.lean")).unwrap().get("id").unwrap().as_u64().unwrap();
    leanfastd::control::text(&s.cfg.socket, &Request::Cancel(a_id)).unwrap();
    assert_eq!(wait_out(second), answered("b.lean", "sleep 1\n"));
    assert_eq!(wait_out(first), killed(s.cfg.cancel_exit_code, "killed: cancelled"));

    let v = s.verdicts(&server);
    let b = v.iter().find(|x| x.get("file").unwrap().as_str() == Some("b.lean")).unwrap();
    let hold = b.get("hold_ms").unwrap();
    assert_eq!(members(hold), ["capacity", "slot"], "{b}");
    let held = ms_of(hold, &["capacity"]);
    let (low, high) = (ms(lowered - queued), ms(seen - spawned));
    assert!(held >= low && held <= high, "capacity {held} ms, expected {low}..{high}: {b}");
    assert!(ms_of(hold, &["slot"]) > 100.0, "{b}");
    assert!((parts_sum(hold) - ms_of(b, &["queue_ms"])).abs() < 0.05, "{b}");

    // `status` adds them up since the start and since the last reset; a reset starts the latter anew.
    let st = Json::parse(&leanfastd::control::text(&s.cfg.socket, &Request::StatusReset).unwrap()).unwrap();
    for at in [&st, st.get("since_reset").unwrap()] {
        assert!((ms_of(at, &["hold_ms", "capacity"]) - held).abs() < 0.05, "{st}");
        assert!(ms_of(at, &["hold_ms", "slot"]) >= ms_of(hold, &["slot"]) - 0.05, "{st}");
        assert!(ms_of(at, &["pre_ms", "read"]) > 0.0, "{st}");
    }
    let st = status(&server);
    let since = st.get("since_reset").unwrap();
    assert_eq!(parts_sum(since.get("hold_ms").unwrap()), 0.0, "{st}");
    assert_eq!(parts_sum(since.get("pre_ms").unwrap()), 0.0, "{st}");
    assert!((ms_of(&st, &["hold_ms", "capacity"]) - held).abs() < 0.05, "{st}");
    stop(server);
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[test]
fn the_verdict_line_splits_the_time_before_the_queue_and_shows_memory_and_events() {
    let mut s = Scratch::new();
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_check_bytes = 2 << 30;
    let engine = Arc::new(FakeEngine::default());
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let x = s.file("x.lean", "x\n");
    assert_eq!(s.run(&[&x]), answered("x.lean", "x\n"));
    server.flush();
    assert_eq!(s.run(&[&x]), answered("x.lean", "x\n"));
    // 100 MB at the start and one more every millisecond.
    // its own threads hold what the engine's figure says (a check is charged no more than its own)
    let grows = s.file("grows.lean", "sleep 300 mem=104857600 grow=1048576 own=104857600 owngrow=1048576\n");
    assert_eq!(s.run(&[&grows]), answered("grows.lean", "sleep 300 mem=104857600 grow=1048576 own=104857600 owngrow=1048576\n"));
    // Over the per-check limit by both figures: killed and taken into the quarantine; the same bytes
    // again are answered "killed" at once.
    let big = s.file("big.lean", "sleep 60000 mem=3000000000 own=2900000000\n");
    assert_eq!(s.run(&[&big]).code, Some(137));
    assert_eq!(s.run(&[&big]).code, Some(137));
    // A check shorter than the memory poll has the figures of its end.
    let short = s.file("short.lean", &format!("exit 0 mem={} own={}\n", 200 * MB, 150 * MB));
    assert_eq!(s.run(&[&short]).code, Some(0));

    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "engine", "memory", "memory", "engine"]);
    let all = ["read", "admit", "deps", "key", "cache", "unconfirmed", "quarantine", "sched", "other"];
    assert_eq!(members(v[0].get("pre_ms").unwrap()), all, "{}", v[0]);
    // A cache hit is answered before the scheduler sees it.
    assert_eq!(members(v[1].get("pre_ms").unwrap()), ["read", "admit", "deps", "key", "cache", "other"], "{}", v[1]);
    assert!(v[1].get("hold_ms").is_none() && v[1].get("queue_ms").is_none(), "{}", v[1]);
    for x in &v[..3] {
        let spent = parts_sum(x.get("pre_ms").unwrap()) + x.get("queue_ms").and_then(Json::as_f64).unwrap_or(0.0)
            + x.get("run_ms").and_then(Json::as_f64).unwrap_or(0.0);
        assert!(spent <= ms_of(x, &["ms"]) + 0.05, "{x}");
    }
    let (last, peak) = (ms_of(&v[2], &["mem_last_mb"]), ms_of(&v[2], &["mem_peak_mb"]));
    assert!(last > 100.0 && peak >= last && peak < 1000.0, "{}", v[2]);
    assert!(v[0].get("mem_last_mb").is_none() && v[0].get("events").is_none(), "{}", v[0]);
    assert_eq!(v[3].get("events").unwrap().to_string(), r#"["quarantined","check_limit","memory_killed","server_killed"]"#, "{}", v[3]);
    // charged its own figure (2765 MB), not the engine's 2861 MB
    assert!(ms_of(&v[3], &["mem_last_mb"]) > 2700.0 && ms_of(&v[3], &["mem_last_mb"]) <= ms_of(&v[3], &["mem_thread_mb"]), "{}", v[3]);
    assert_eq!(v[4].get("events").unwrap().to_string(), r#"["quarantine_hit","memory_killed","server_killed"]"#, "{}", v[4]);
    let end = |k: &str| ms_of(&v[5], &[k]);
    // the engine's 200 MB at its end, charged no more than its own 150 MB
    assert_eq!((end("mem_last_mb"), end("mem_peak_mb"), end("mem_thread_mb")), (150.0, 150.0, 150.0), "{}", v[5]);
    stop(server);
}

const MB: u64 = 1 << 20;
/// More than the most the server goes past its abort limit while checks can still be stopped (its
/// margin: at most 4 GB, less on a machine with less memory beside the limit): a footprint this far
/// over the abort limit makes it leave at once, whatever runs.
const PAST_ABORT_MARGIN: u64 = 5 << 30;

fn verdict_of_file<'a>(v: &'a [Json], file: &str) -> &'a Json {
    v.iter().find(|x| x.get("file").unwrap().as_str() == Some(file)).unwrap_or_else(|| panic!("no verdict for {file}"))
}

fn checks_by_state(server: &leanfastd::Server, state: &str) -> Vec<String> {
    let st = status(server);
    let checks = st.get("checks").unwrap().as_arr().unwrap();
    checks.iter().filter(|c| c.get("state").unwrap().as_str() == Some(state)).map(|c| c.get("file").unwrap().as_str().unwrap().to_string()).collect()
}

/// The real case: one check runs away, three beside it are innocent, and the engine's figure for each
/// of them counts the runaway's growth too. Only the runaway is over the shared lane's limit by its own
/// threads: it alone is stopped and requeued to the solo lane, its client waiting on. It runs again
/// in the solo lane beside the innocents (its reservation fits), which answer undisturbed, and over the
/// solo lane's limit there it is the culprit: 137 "killed: memory, N GB, culprit", in the quarantine, with a bug bundle.
#[test]
fn a_runaway_beside_innocents_is_requeued_alone_and_answered_as_the_culprit() {
    let mut s = Scratch::new();
    s.cfg.memory_check_bytes = 3000 * MB;
    s.cfg.memory_solo_bytes = 6000 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 200;
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    let engine = Arc::new(FakeEngine::default());
    engine.threads_hidden.store(true, SeqCst);
    let server = s.start_with(engine.clone(), counting_threads(&engine, ServerOptions::default()));
    // 10 MB a millisecond of its own: past 3000 MB about 0.2 s after its start, past 6000 MB 0.5 s
    // after the start of its run alone.
    let runaway_text = format!("sleep 60000 mem={} grow={} own={} owngrow={}\n", 1000 * MB, 10 * MB, 1000 * MB, 10 * MB);
    let runaway = s.file("runaway.lean", &runaway_text);
    let texts: Vec<String> =
        (0..3).map(|i| format!("sleep 2000 mem={} grow={} own={}\n-- {i}\n", 3500 * MB, 10 * MB, (20 + 20 * i) * MB)).collect();
    let innocents: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("innocent{i}.lean"), t)).collect();
    let mut files = vec![runaway.as_str()];
    files.extend(innocents.iter().map(String::as_str));
    let mut running = start_in_order(&s, &server, &files, false);
    engine.threads_hidden.store(false, SeqCst);
    // Stopped in the shared lane and requeued to the solo lane, where it starts beside the innocents
    // as soon as its reservation fits (no soft limit here: at once); they run on undisturbed.
    let runaway_row = || {
        let st = status(&server);
        st.get("checks").unwrap().as_arr().unwrap().iter().find(|c| c.get("file").unwrap().as_str() == Some("runaway.lean")).cloned()
    };
    wait_for("the runaway to be requeued", || runaway_row().is_some_and(|r| r.get("lane").and_then(Json::as_str) == Some("solo")));
    let row = runaway_row().unwrap();
    assert!(num(&row, &["peak_bytes"]) >= 3000 * MB, "{row}");
    let mut innocents_running: Vec<String> = running_files(&server).into_iter().filter(|f| f.starts_with("innocent")).collect();
    innocents_running.sort();
    assert_eq!(innocents_running, ["innocent0.lean", "innocent1.lean", "innocent2.lean"]);
    for (c, (i, t)) in running.drain(1..).zip(texts.iter().enumerate()) {
        assert_eq!(wait_out(c), answered(&format!("innocent{i}.lean"), t));
    }
    // Its one client waited on the same connection and is answered by the solo run.
    let out = wait_out(running.remove(0));
    assert_eq!((out.code, out.stdout.as_str()), (Some(137), ""));
    assert!(out.stderr.starts_with("leanfast: killed: memory, ") && out.stderr.contains(" GB, culprit"), "{out:?}");
    assert_eq!(engine.calls.load(SeqCst), 5);
    let st = status(&server);
    assert_eq!((num(&st, &["memory", "check_limit_cancels"]), num(&st, &["memory", "sheds"]), num(&st, &["quarantine", "added"])), (2, 0, 1));
    let v = s.verdicts(&server);
    let tries: Vec<&Json> = v.iter().filter(|x| x.get("file").unwrap().as_str() == Some("runaway.lean")).collect();
    assert_eq!(tries.len(), 2, "{v:?}");
    let reason = tries[0].get("reason").unwrap().as_str().unwrap();
    assert!(reason.starts_with("stopped for memory at ") && reason.contains(" GB (its own threads): requeued: solo lane, "), "{reason}");
    let vr = tries[1];
    let events = vr.get("events").unwrap().to_string();
    assert!(events.contains("\"solo\"") && events.contains("\"memory_culprit\"") && events.contains("\"retried\""), "{vr}");
    assert!(ms_of(vr, &["mem_thread_mb"]) >= 6000.0, "{vr}");
    for i in 0..3 {
        let vi = verdict_of_file(&v, &format!("innocent{i}.lean"));
        assert_eq!((vi.get("path").unwrap().as_str(), vi.get("events")), (Some("engine"), None), "{vi}");
        assert_eq!(ms_of(vi, &["mem_thread_mb"]), (20 + 20 * i) as f64, "{vi}");
    }
    // A bundle with its bytes, and the same bytes again are answered at once from the quarantine.
    let bundles: Vec<_> = fs::read_dir(&bugs).unwrap().flatten().collect();
    assert_eq!(bundles.len(), 1, "{bundles:?}");
    let again = s.run(&[&s.file("again.lean", &runaway_text)]);
    assert_eq!((again.code, again.stdout.as_str()), (Some(137), ""));
    assert!(again.stderr.contains("culprit"), "{again:?}");
    assert_eq!(engine.calls.load(SeqCst), 5);
    stop(server);
}

/// What the watchdog reads of the fake engine: every thread the scheduler gave up on (it calls
/// `Engine::kill` for it) counts as abandoned.
struct KillsAsAbandoned(Arc<FakeEngine>);

impl leanfastd::watchdog::Vitals for KillsAsAbandoned {
    fn healthy(&self, _timeout: Duration) -> bool {
        true
    }
    fn import_lock_held(&self) -> Option<Duration> {
        None
    }
    fn killed_threads(&self) -> u64 {
        0
    }
    fn abandoned_threads(&self) -> u64 {
        self.0.kills.load(SeqCst) as u64
    }
}

/// With `watchdog_abandoned_threads` 3 the server keeps serving at full concurrency with one or two
/// parked threads, counts what they hold, and still leaves at an idle moment over the idle limit.
#[test]
fn parked_threads_below_the_abandoned_limit_keep_the_server_serving() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 2;
    s.cfg.cancel_grace_s = 0.2;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_idle_restart_bytes = 5000;
    s.cfg.memory_idle_exit_s = 0.3;
    s.cfg.watchdog_abandoned_threads = 3;
    let engine = Arc::new(FakeEngine::default());
    let stuck = Arc::new(std::sync::Mutex::new(String::new()));
    let said = stuck.clone();
    let settings = leanfastd::watchdog::Settings {
        period: Duration::from_millis(20),
        import_limit: Duration::ZERO,
        canary_idle: Duration::from_millis(100),
        canary_timeout: Duration::from_secs(5),
        ..leanfastd::watchdog::Settings::from_config(&s.cfg)
    };
    assert_eq!(settings.abandoned_limit, 3);
    let watched = leanfastd::watchdog::watch_with(
        engine.clone(),
        Arc::new(KillsAsAbandoned(engine.clone())),
        settings,
        Box::new(move |why| *said.lock().unwrap() = why.to_string()),
    );
    let footprint = Arc::new(AtomicU64::new(4000));
    let fp = footprint.clone();
    let server = s.start_with(watched, ServerOptions { footprint: Arc::new(move || Some(fp.load(SeqCst))), ..ServerOptions::default() });
    let park = |n: usize| {
        let f = s.file(&format!("park{n}.lean"), &format!("hang 60000\n-- {n}\n"));
        let child = s.spawn(&[&f]);
        wait_for("the check to run", || running_files(&server).contains(&f));
        let id = running_ids(&server).into_iter().find(|c| c.1 == f).unwrap().0;
        leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id)).unwrap();
        assert_eq!(wait_out(child), killed(130, "killed: cancelled"));
        wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == n as u64);
    };
    for n in 1..=2 {
        park(n);
        let st = status(&server);
        // The parked thread's slot was given to a new thread; the server says it is healthy.
        assert_eq!((num(&st, &["workers"]), num(&st, &["concurrency"])), (2, 2), "{st}");
        assert_eq!(st.get("healthy").unwrap().as_bool(), Some(true), "{st}");
        assert_eq!(num(&st, &["engine", "abandoned_threads"]), n as u64);
        let lost = st.get("checks").unwrap().as_arr().unwrap().iter().filter(|c| c.get("state").unwrap().as_str() == Some("lost")).count();
        assert_eq!(lost, n, "{st}");
        // The parked threads are not running checks as far as the watchdog is concerned.
        assert_eq!(num(&st, &["engine", "checks_running"]), 0, "{st}");
    }
    // So the canary runs in the quiet moment (the fake engine's answer is wrong for it, which is
    // only counted).
    wait_for("a canary", || num(&status(&server), &["engine", "watchdog", "canaries"]) >= 1);
    // Two checks at once, on the engine: the full concurrency. Each runs long enough for the other
    // to start beside it on a loaded machine.
    let both: Vec<String> = (0..2).map(|i| s.file(&format!("ok{i}.lean"), &format!("sleep 3000\n-- {i}\n"))).collect();
    let children: Vec<_> = both.iter().map(|f| s.spawn(&[f])).collect();
    wait_for("both to run", || num(&status(&server), &["running"]) == 2);
    for (f, c) in both.iter().zip(children) {
        assert_eq!(wait_out(c), answered(f, &read(&s.work().join(f))));
    }
    // Below the abandoned limit, the watchdog lets it be; the footprint is the process's, all of it.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(stuck.lock().unwrap().as_str(), "");
    assert_eq!(s.left.load(SeqCst), 0);
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "footprint_bytes"]), 4000);
    assert_eq!((num(&st, &["memory", "sheds"]), num(&st, &["memory", "check_limit_cancels"])), (0, 0));
    // Over the idle limit with nothing running (the parked threads do not count as running): it leaves.
    footprint.store(6000, SeqCst);
    wait_for("the idle restart", || s.left.load(SeqCst) == 75);
    assert_eq!(stuck.lock().unwrap().as_str(), "");
    stop(server);
}

/// The third parked thread reaches the limit: it is not replaced, the server is not healthy, and the
/// watchdog asks for a restart at the first moment without a running check.
#[test]
fn the_third_parked_thread_is_not_replaced_and_the_watchdog_restarts_at_the_first_quiet_moment() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.cancel_grace_s = 0.2;
    let engine = Arc::new(FakeEngine::default());
    let stuck = Arc::new(std::sync::Mutex::new(String::new()));
    let said = stuck.clone();
    let settings = leanfastd::watchdog::Settings {
        period: Duration::from_millis(20),
        import_limit: Duration::ZERO,
        canary_idle: Duration::ZERO,
        abandoned_limit: 3,
        ..leanfastd::watchdog::Settings::from_config(&s.cfg)
    };
    let watched = leanfastd::watchdog::watch_with(
        engine.clone(),
        Arc::new(KillsAsAbandoned(engine.clone())),
        settings,
        Box::new(move |why| *said.lock().unwrap() = why.to_string()),
    );
    let server = s.start(watched);
    for n in 1..=3u64 {
        let f = s.file(&format!("park{n}.lean"), &format!("hang 60000\n-- {n}\n"));
        let child = s.spawn(&[&f]);
        wait_for("the check to run", || running_files(&server).contains(&f));
        let id = running_ids(&server).into_iter().find(|c| c.1 == f).unwrap().0;
        leanfastd::control::text(&s.cfg.socket, &Request::Cancel(id)).unwrap();
        assert_eq!(wait_out(child), killed(130, "killed: cancelled"));
        wait_for("the thread to be given up", || num(&status(&server), &["lost_threads"]) == n);
    }
    let st = status(&server);
    // `max_lost_workers` (2) parked threads are replaced, the third keeps its slot.
    assert_eq!((num(&st, &["workers"]), st.get("healthy").unwrap().as_bool()), (3, Some(false)), "{st}");
    // Nothing runs (the parked threads do not count, once the watchdog has seen the third given up):
    // the watchdog asks for the restart at once, not at the end of its drain (60 s).
    wait_for("the parked threads not to count", || num(&status(&server), &["engine", "checks_running"]) == 0);
    let t0 = Instant::now();
    wait_for("the watchdog's restart", || !stuck.lock().unwrap().is_empty());
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert_eq!(stuck.lock().unwrap().as_str(), "check threads given up on and still in the process: 3");
    stop(server);
}

/// Grows `footprint` by `bytes_s` bytes per second, in steps of 10 ms, until the flag is set.
fn grow_footprint(footprint: &Arc<AtomicU64>, bytes_s: u64) -> (Arc<std::sync::atomic::AtomicBool>, thread::JoinHandle<()>) {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (fp, flag) = (footprint.clone(), stop.clone());
    let h = thread::spawn(move || {
        while !flag.load(SeqCst) {
            fp.fetch_add(bytes_s / 100, SeqCst);
            thread::sleep(Duration::from_millis(10));
        }
    });
    (stop, h)
}

/// The file of the victim of a memory decision, from its table of checks.
fn victim_file(d: &Json) -> Option<String> {
    let victim = d.get("victim").and_then(Json::as_u64)?;
    let rows = d.get("checks")?.as_arr()?;
    let row = rows.iter().find(|r| r.get("id").and_then(Json::as_u64) == Some(victim))?;
    row.get("file")?.as_str().map(str::to_string)
}

fn last_decision(server: &leanfastd::Server) -> Json {
    status(server).get("memory").unwrap().get("last_decision").cloned().unwrap_or(Json::Null)
}

/// The RC1 box failure: a drain had begun at the soft limit, and growth went on past the hard limit to
/// the abort limit before the drain's end, because the hard limit was not looked at during a drain.
/// Growth above the hard limit during a drain stops the largest check (here the one that grew), and the
/// server stays.
#[test]
fn growth_over_the_hard_limit_during_a_drain_stops_the_check_that_grows() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_soft_bytes = 1 << 30;
    s.cfg.memory_hard_bytes = 3 << 30;
    s.cfg.memory_drain_s = 30.0;
    // longer than the window of the growth figure, which the step to 1.5 GB leaves after 1.5 s
    s.cfg.memory_release_wait_s = 2.0;
    s.cfg.shed_cooldown_ms = 60_000;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    let a = s.file("a.lean", &format!("sleep 60000 mem={MB} own={}\n", 100 * MB));
    // b grows by 30 MB/s by its own threads: too slowly to be stopped before the hard limit (it would
    // take the footprint over it within the stop path's latency only at 1.5 GB / 8.5 s and more)
    let b = s.file("b.lean", &format!("sleep 60000 mem={MB} own={} owngrow={}\n", 100 * MB, 30 * MB / 1000));
    let running = start_in_order(&s, &server, &[&a, &b], false);
    set_footprint(&server, &footprint, 3 << 29);
    wait_for("the drain", || admission(&server) == "draining");
    assert_eq!(num(&status(&server), &["memory", "sheds"]), 0);
    let (halt, h) = grow_footprint(&footprint, 2 << 30);
    wait_for("a check to be stopped during the drain", || num(&status(&server), &["memory", "sheds"]) == 1);
    halt.store(true, SeqCst);
    h.join().unwrap();
    assert_eq!((admission(&server), s.left.load(SeqCst)), ("draining".to_string(), 0));
    let d = last_decision(&server);
    assert_eq!(victim_file(&d).as_deref(), Some("b.lean"), "{d}");
    assert!(d.get("why").unwrap().as_str().unwrap().contains("over the hard limit"), "{d}");
    // the most recently started (b; neither is over its reservation)
    assert!(d.get("choice").unwrap().as_str().unwrap().contains("the most recently started check"), "{d}");
    let rows = d.get("checks").unwrap().as_arr().unwrap();
    assert_eq!(rows.len(), 2, "{d}");
    assert!(rows.iter().all(|r| r.get("thread_bytes").and_then(Json::as_u64).is_some()), "{d}");
    footprint.store(10, SeqCst);
    wait_for("admission to open", || admission(&server) == "open");
    stop(server);
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

/// A memory victim (stopped at the hard limit) whose thread is given up and keeps its memory: under the
/// hard limit again and once the
/// footprint no longer grows, the server does not leave with checks in flight. Admission stays held,
/// the running checks finish here, and the server leaves when none runs.
fn given_up_victim_held(s: &mut Scratch) -> (leanfastd::Server, Arc<AtomicU64>, Vec<std::process::Child>) {
    s.cfg.memory_soft_bytes = 1 << 30;
    s.cfg.memory_hard_bytes = 3 << 30;
    s.cfg.memory_poll_ms = 20;
    // one check stopped: the growth figure goes on counting the growth for its window
    s.cfg.shed_cooldown_ms = 60_000;
    s.cfg.memory_release_wait_s = 2.0;
    s.cfg.memory_drain_s = 5.0;
    s.cfg.memory_idle_exit_s = 0.3;
    s.cfg.cancel_grace_s = 0.3;
    s.cfg.memory_kill_wait_s = 0.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(s, engine.clone(), ServerOptions::default());
    // without figures per check the victim is the one running longest: a, which ignores its cancel
    let a = s.file("a.lean", "hang 8000\n");
    let b = s.file("b.lean", "sleep 5000\n-- b\n");
    let running = start_in_order(s, &server, &[&a, &b], false);
    // no stop under the hard limit: the footprint grows past it, a is stopped there, and the footprint
    // falls back under it (what a keeps) and holds still
    set_footprint(&server, &footprint, 5 << 29);
    let (halt, h) = grow_footprint(&footprint, 400 << 20);
    wait_for("a to be stopped", || num(&status(&server), &["memory", "sheds"]) == 1);
    halt.store(true, SeqCst);
    h.join().unwrap();
    footprint.store(5 << 29, SeqCst);
    wait_for("a to be given up", || engine.kills.load(SeqCst) == 1);
    wait_for("the hold", || status(&server).get("memory").unwrap().get("held_for_given_up").and_then(Json::as_u64) == Some(1));
    assert!(footprint.load(SeqCst) < 3 << 30);
    assert_eq!((admission(&server).as_str() != "draining", s.left.load(SeqCst)), (true, 0));
    (server, footprint, running)
}

#[test]
fn a_given_up_victim_that_keeps_its_memory_under_the_hard_limit_lets_the_running_checks_finish() {
    let mut s = Scratch::new();
    let (server, _footprint, mut running) = given_up_victim_held(&mut s);
    // b ends in this server, not in the next one; then the requeued run of a, which waits, runs here
    // too (the server does not leave while a request waits under the hard limit); then nothing runs
    // and the server leaves
    assert_eq!(wait_out(running.remove(1)), answered("b.lean", "sleep 5000\n-- b\n"));
    assert_eq!(wait_out(running.remove(0)), answered("a.lean", "hang 8000\n"));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert_eq!(files_with(&v, "engine"), ["a.lean", "b.lean"], "{v:?}");
}

/// Over the hard limit, a given-up victim that keeps its memory no longer drains the server (soak rc9b,
/// lf-bench-7: during that drain no further check was stopped, and the abort limit ended the server):
/// the running check goes on (stopped only if the footprint calls for it, here not within the
/// cooldown) and is answered in this server; with nothing left to run, the server leaves for the
/// memory nothing holds.
#[test]
fn a_given_up_victim_that_keeps_its_memory_over_the_hard_limit_does_not_drain_the_server() {
    let mut s = Scratch::new();
    let (server, footprint, mut running) = given_up_victim_held(&mut s);
    set_footprint(&server, &footprint, 7 << 29);
    let b = running.remove(1);
    let t0 = Instant::now();
    while s.left.load(SeqCst) == 0 && t0.elapsed() < Duration::from_secs(10) {
        assert_ne!(admission(&server), "draining");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(wait_out(b), answered("b.lean", "sleep 5000\n-- b\n"));
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert_eq!(files_with(&v, "engine"), ["b.lean"], "{v:?}");
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

/// Soak rc7: a request waited 760 s for admission behind memory of given-up checks, which only a
/// fresh process gets back, until the running checks happened to finish. Held that way for
/// `memory_held_restart_s` while a request waits, the server drains: no new check starts. It never cuts
/// a running check (rc9j, lf-bench-2: such a drain left 60 s on and cut 5 checks, one of which then
/// missed its deadline): past `memory_drain_s` it waits on, the running check is answered here, and
/// the server leaves with nothing running (an idle exit); the waiting request is answered by the next.
#[test]
fn a_request_held_behind_given_up_memory_drains_the_server_without_cutting_a_running_check() {
    let mut s = Scratch::new();
    s.cfg.memory_soft_bytes = 1 << 30;
    s.cfg.memory_hard_bytes = 3 << 30;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_answer = MemoryAnswer::Killed;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_release_wait_s = 600.0;
    s.cfg.memory_drain_s = 1.0;
    s.cfg.memory_held_restart_s = 1.0;
    s.cfg.memory_idle_exit_s = 0.3;
    s.cfg.cancel_grace_s = 0.3;
    s.cfg.timeout_s = 30.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    footprint.store(500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    // b runs on, well past the drain's limit; a holds 1.5 GB, is stopped over its own limit, ignores
    // its cancel and keeps it
    let b_text = format!("sleep 7000 mem={MB} own={}\n-- b\n", 10 * MB);
    let b = s.file("b.lean", &b_text);
    let mut running = start_in_order(&s, &server, &[&b], true);
    footprint.store(510 * MB, SeqCst);
    let a = s.file("a.lean", &format!("hang 30000 mem={MB} own={}\n", 1500 * MB));
    running.push(s.spawn(&[&a]));
    wait_for("a to run", || running_files(&server).len() == 2);
    footprint.store(2010 * MB, SeqCst);
    wait_for("a to be given up", || engine.kills.load(SeqCst) == 1);
    wait_for("its memory to count as given up", || num(&status(&server), &["memory", "given_up_held_bytes"]) > 0);
    let c = s.file("c.lean", "y\n");
    let waiting = s.patient_client(60_000).arg(&c).spawn().unwrap();
    wait_for("c to queue", || num(&status(&server), &["queued"]) == 1);
    assert_eq!(admission(&server), "memory", "{}", status(&server));
    wait_for("the drain", || admission(&server) == "draining");
    assert_eq!(num(&status(&server), &["memory", "held_memory_drains"]), 1);
    // past the drain's limit, b still runs and the server stays
    thread::sleep(Duration::from_millis(2000));
    assert_eq!(s.left.load(SeqCst), 0);
    assert_eq!(running_files(&server), ["b.lean"]);
    assert_eq!(admission(&server), "draining");
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "exits", "cutting"]), 0, "{st}");
    // b is answered here; then the server leaves with nothing running
    assert_eq!(wait_out(running.remove(0)), answered("b.lean", &b_text));
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    assert_eq!(s.left.load(SeqCst), 75);
    server.join();
    let v = s.verdicts_on_disk();
    assert_eq!(files_with(&v, "engine"), ["b.lean"], "{v:?}");
    assert!(!files_with(&v, "retry").contains(&"b.lean".to_string()), "{v:?}");
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    assert_eq!(wait_out(waiting), answered("c.lean", "y\n"));
    stop(next);
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

/// Growth over the hard limit stops the largest check by its own figure, not the fastest-growing one
/// and not on a projection (rc9i, lf-bench-3b: fa81dd9dc4ca was stopped at 7.9 GB "grows by 310 MB/s
/// ... within 5.0 s" while other checks held most of the footprint). No stop under the hard limit
/// however fast the footprint grows toward the abort limit.
#[test]
fn growth_over_the_hard_limit_stops_the_largest_check_not_the_fastest() {
    let mut s = Scratch::new();
    escalating(&mut s);
    s.cfg.memory_soft_bytes = 1 << 30;
    s.cfg.memory_hard_bytes = 5 << 30;
    s.cfg.memory_abort_bytes = 12 << 30;
    s.cfg.memory_release_wait_s = 600.0;
    s.cfg.shed_cooldown_ms = 60_000;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    // young grows fastest; still holds the most and does not grow
    let files: Vec<String> = [("old.lean", MB / 5, 100 * MB), ("young.lean", 2 * MB / 5, 100 * MB), ("still.lean", 0, 3000 * MB)]
        .iter()
        .map(|(n, g, own)| s.file(n, &format!("sleep 60000 mem={MB} own={own} owngrow={g}\n")))
        .collect();
    // under the soft limit, and old enough to have left the growth figure's window
    footprint.store(900 * MB, SeqCst);
    let mut running = start_in_order(&s, &server, &[&files[0]], false);
    thread::sleep(Duration::from_millis(400));
    for (i, f) in files[1..].iter().enumerate() {
        running.push(s.spawn(&[f]));
        wait_for("the check to start", || running_ids(&server).len() == i + 2);
    }
    wait_for("the engine to report for every check", || engine.memory_reports() == 3);
    thread::sleep(Duration::from_millis(1200));
    // over the soft limit, growing by 2 GB/s toward the abort limit: nothing is stopped under the hard
    // limit
    set_footprint(&server, &footprint, 3 << 29);
    let (halt, h) = grow_footprint(&footprint, 2 << 30);
    wait_for("a check to be stopped", || num(&status(&server), &["memory", "sheds"]) == 1);
    let at = footprint.load(SeqCst);
    halt.store(true, SeqCst);
    h.join().unwrap();
    assert!(at > 5 << 30, "stopped at {} MB, under the hard limit", at >> 20);
    assert_eq!(s.left.load(SeqCst), 0);
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "early_stops"]), 0, "{st}");
    let d = last_decision(&server);
    assert!(d.get("why").unwrap().as_str().unwrap().contains("over the hard limit"), "{d}");
    // the largest, not the fastest (the drain's decision that follows has it as stopping)
    let stopping: Vec<&str> = d.get("checks").unwrap().as_arr().unwrap().iter().filter(|r| r.get("stopping").and_then(Json::as_bool) == Some(true)).filter_map(|r| r.get("file").and_then(Json::as_str)).collect();
    assert_eq!(stopping, ["still.lean"], "{d}");
    footprint.store(10, SeqCst);
    wait_for("admission to open", || admission(&server) == "open");
    stop(server);
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

/// Soak rc7 (23:31:42, 00:16:56): over the soft limit and growing, memory stops chose checks that held
/// 0 MB and 0.5 GB of a 41-45 GB footprint; the footprint was memory of given-up checks. Under the hard
/// limit nothing is stopped, however fast a check grows (rc9i: stops on a projection cut heavy checks
/// that stock answers; admission stays held, the running checks finish); over it, the largest goes.
#[test]
fn under_the_hard_limit_no_check_is_stopped_and_over_it_the_largest_goes() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_soft_bytes = 1 << 30;
    s.cfg.memory_hard_bytes = 6656 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    // the escalation as in production (`memory_soft_drain` off: `relieve`)
    s.cfg.memory_drain_s = 60.0;
    let engine = Arc::new(FakeEngine::default());
    let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
    footprint.store(500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 500 * MB);
    let small: Vec<String> = ["a.lean", "b.lean"].iter().map(|n| s.file(n, &format!("sleep 60000 mem={MB} own={}\n-- {n}\n", 100 * MB))).collect();
    let mut running = start_in_order(&s, &server, &[&small[0], &small[1]], false);
    wait_for("the engine to report for every check", || engine.memory_reports() == 2);
    // 3 GB, growing by 50 MB/s: memory the running checks do not hold, far from the hard limit
    set_footprint(&server, &footprint, 3 << 30);
    let (halt, h) = grow_footprint(&footprint, 50 * MB);
    wait_for("admission held", || admission(&server) == "memory");
    thread::sleep(Duration::from_millis(2000));
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "sheds"]), 0, "{st}");
    assert_eq!(running_files(&server), ["a.lean", "b.lean"]);
    halt.store(true, SeqCst);
    h.join().unwrap();
    // a check growing by 200 MB/s by its own threads, the footprint by 600 MB/s: not stopped under the
    // hard limit; stopped once the footprint is over it, as the largest
    let big = s.file("big.lean", &format!("sleep 60000 mem={MB} own={} owngrow={}\n-- big\n", 200 * MB, MB / 5));
    footprint.store(600 * MB, SeqCst);
    wait_for("admission to open", || admission(&server) == "open");
    running.push(s.spawn(&[&big]));
    wait_for("big to run", || running_files(&server).len() == 3);
    set_footprint(&server, &footprint, 3 << 30);
    let (halt, h) = grow_footprint(&footprint, 600 * MB);
    let t0 = Instant::now();
    while num(&status(&server), &["memory", "sheds"]) == 0 {
        assert!(t0.elapsed() < Duration::from_secs(30), "not stopped: {}", status(&server));
        thread::sleep(Duration::from_millis(20));
    }
    let at = footprint.load(SeqCst);
    halt.store(true, SeqCst);
    h.join().unwrap();
    assert!(at > 6656 * MB, "stopped at {} MB, under the hard limit", at >> 20);
    let st = status(&server);
    assert_eq!(num(&st, &["memory", "early_stops"]), 0, "{st}");
    let d = last_decision(&server);
    assert_eq!(victim_file(&d).as_deref(), Some("big.lean"), "{d}");
    assert!(d.get("why").and_then(Json::as_str).is_some_and(|w| w.contains("over the hard limit")), "{d}");
    footprint.store(10, SeqCst);
    stop(server);
    running.into_iter().for_each(|c| drop(wait_out(c)));
}

#[test]
fn thread_count_and_memory_options_are_accepted_anywhere_and_change_nothing() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let f = s.file("a.lean", "x\n");
    let f = f.as_str();
    let many: &[&[&str]] = &[
        &[f], &["-j1", f], &["-j", "4", f], &[f, "--threads=8"], &["-j2", f, "-j", "3"],
        &["-M", "2048", f], &["-M2048", f], &[f, "--memory=8192"], &["--memory", "100", f, "-j", "2"], &["--threads", "2", f],
    ];
    for args in many {
        assert_eq!(s.run(args), answered("a.lean", "x\n"), "{args:?}");
    }
    // One identity: the options are not part of the request.
    assert_eq!(engine.calls.load(SeqCst), 1);
    stop(server);
}

#[test]
fn a_file_stock_cannot_read_is_answered_as_stock_and_files_no_bug() {
    let s = Scratch::new();
    let bugs = s.dir.join("bugs");
    let cfg = client_config(&s, &format!(", \"bug_dir\": \"{}\"", bugs.display()));
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    let missing = s.dir.join("missing.lean").display().to_string();
    let f = s.file("a.lean", "x\n");
    let not_dir = format!("{f}/b.lean");
    let dir = s.dir.display().to_string();
    let cases = [
        (missing.clone(), format!("no such file or directory (error code: 4294967294)\n  file: {missing}\n")),
        (not_dir.clone(), format!("inappropriate type (error code: 4294967276, not a directory)\n  file: {not_dir}\n")),
        (dir, "inappropriate type (error code: 21, is a directory)\n".to_string()),
    ];
    for (arg, stderr) in cases {
        let out = Ran::from(s.client().env("LEANFAST_CONFIG", &cfg).arg(&arg).output().unwrap());
        assert_eq!(out, Ran { stdout: String::new(), stderr, code: Some(1) });
    }
    assert!(bundles(&bugs).is_empty());
    assert_eq!(engine.calls.load(SeqCst), 0);
    stop(server);
}

#[test]
fn status_shows_whether_the_background_index_sets_are_ready() {
    let s = Scratch::new();
    let engine = Arc::new(FakeEngine::default());
    let server = s.start(engine.clone());
    engine.index_sets_queued.store(2, SeqCst);
    let st = status(&server);
    assert_eq!((num(&st, &["indexes", "queued"]), num(&st, &["indexes", "building"])), (2, 0));
    assert_eq!(st.get("indexes").and_then(|i| i.get("ready")).and_then(Json::as_bool), Some(false));
    engine.index_sets_queued.store(0, SeqCst);
    let st = status(&server);
    assert_eq!(st.get("indexes").and_then(|i| i.get("ready")).and_then(Json::as_bool), Some(true));
    // The same, with what went wrong, in one place.
    let h = st.get("health").unwrap();
    assert_eq!(h.get("indexes"), st.get("indexes"));
    assert_eq!(h.get("release").and_then(|r| r.get("version")).and_then(Json::as_str), Some(lf_core::bugs::VERSION));
    assert_eq!((num(h, &["stalls", "count"]), num(h, &["crashes", "quarantined"]), num(h, &["crashes", "suspects"])), (0, 0, 0));
    assert_eq!(h.get("runtime_tasks"), Some(&Json::Null));
    assert!(h.get("restarts").is_some());
    stop(server);
}

#[test]
fn a_file_that_crashed_the_server_before_files_a_bundle_with_the_journal() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    // What a server that died while checking `c.lean` alone leaves: the journal and the file's bytes.
    let text = "sleep 10\nthe crasher\n";
    let hash = lf_core::identity::Key::of_contents(text.as_bytes());
    let record = |json: String| {
        let mut b = json.into_bytes();
        b.resize(leanfastd::crashlog::RECORD - 1, b' ');
        b.push(b'\n');
        b
    };
    let mut journal = record("{\"pid\":999999,\"state\":\"running\",\"footprint\":0,\"at_ms\":1}".into());
    journal.extend(record(format!(
        "{{\"id\":4,\"hash\":\"{}\",\"file\":\"c.lean\",\"start_ms\":1,\"solo\":true,\"solo_ended\":false,\"mem\":0,\"peak\":0,\"thread\":null,\"thread_peak\":0}}",
        hash.hex()
    )));
    fs::create_dir_all(&s.cfg.store).unwrap();
    fs::write(leanfastd::crashlog::journal_file(&s.cfg.store), journal).unwrap();
    let kept = leanfastd::crashlog::bytes_file(&s.cfg.store, &hash);
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    fs::write(&kept, text).unwrap();

    let server = s.start(Arc::new(FakeEngine::default()));
    // The scheduler files it as it starts, beside the listener.
    wait_for("the crash bundle", || !bundles(&bugs).is_empty());
    let b = bundles(&bugs);
    assert_eq!(b.len(), 1, "{b:?}");
    let (id, j) = &b[0];
    assert_eq!(j.get("exit_code").and_then(Json::as_i64), Some(leanfastd::crashlog::CRASH_EXIT as i64));
    assert!(j.get("reason").and_then(Json::as_str).unwrap().starts_with("crash: c.lean it ran alone when the server crashed"), "{j:?}");
    let dir = bugs.join(id);
    assert_eq!(fs::read_to_string(dir.join("c.lean")).unwrap(), text);
    let account = fs::read_to_string(dir.join("crash-journal.txt")).unwrap();
    assert!(account.contains("check 4 (c.lean) ran alone: it crashed the server"), "{account}");
    // A client that sends those bytes again gets the crash answer, and no bundle more.
    let f = s.file("c.lean", text);
    let out = s.run(&[&f]);
    assert_eq!(out.code, None, "{out:?}");
    assert_eq!(bundles(&bugs).len(), 1);
    stop(server);
}

/// A configuration file for the client only: the scratch's socket, and `extra` members.
fn client_config(s: &Scratch, extra: &str) -> std::path::PathBuf {
    let p = s.dir.join("client.json");
    fs::write(&p, format!("{{\"socket\": \"{}\", \"transport\": \"socket\"{extra}}}", s.cfg.socket.display())).unwrap();
    p
}

fn bundles(dir: &std::path::Path) -> Vec<(String, Json)> {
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

fn bug_line(stderr: &str) -> String {
    stderr.lines().find(|l| l.contains("bug filed: ")).unwrap_or_else(|| panic!("no bug line in {stderr:?}")).to_string()
}

#[test]
fn an_internal_error_files_a_bug_bundle_in_the_server() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    let server = s.start(Arc::new(FakeEngine::default()));
    let p = s.file("p.lean", "panic\n");
    let out = s.run(&[&p]);
    assert_eq!(out.code, Some(70));
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(lines[0], "leanfast: internal error: the engine panicked: scripted panic (check 2); this file could not be checked");
    let b = bundles(&bugs);
    assert_eq!(b.len(), 1);
    let (id, j) = &b[0];
    assert_eq!(lines[1], format!("leanfast: bug filed: {id} ({})", bugs.join(id).display()));
    assert_eq!(j.get("origin").and_then(Json::as_str), Some("server"));
    assert_eq!(j.get("check_id").and_then(Json::as_u64), Some(2));
    assert_eq!(j.get("exit_code").and_then(Json::as_u64), Some(70));
    assert_eq!(j.get("cwd").and_then(Json::as_str), Some(s.work().to_str().unwrap()));
    assert_eq!(fs::read(bugs.join(id).join("p.lean")).unwrap(), b"panic\n");
    let log = fs::read_to_string(bugs.join(id).join("server.log")).unwrap();
    assert!(log.lines().nth(1).is_some_and(|l| l.contains("check 2 ")), "{log}");
    // The same bytes again: counted in the first bundle, no second one.
    let again = s.run(&[&p]);
    assert!(bug_line(&again.stderr).contains("these bytes were filed before"), "{again:?}");
    assert_eq!(bundles(&bugs).len(), 1);
    let listed = lf_core::bugs::list(&bugs).unwrap();
    assert_eq!(listed.get("bugs").and_then(Json::as_arr).map(|b| b.len()), Some(1));
    stop(server);
}

#[test]
fn a_client_without_an_answer_files_the_bug_itself() {
    let s = Scratch::new();
    let bugs = s.dir.join("bugs");
    let cfg = client_config(&s, &format!(", \"bug_dir\": \"{}\"", bugs.display()));
    let f = s.file("a.lean", "x\n");
    let out = Ran::from(s.patient_client(300).env("LEANFAST_CONFIG", &cfg).arg(&f).output().unwrap());
    assert_eq!(out.code, Some(75));
    assert!(out.stderr.starts_with(&s.no_server(300).stderr), "{out:?}");
    let b = bundles(&bugs);
    assert_eq!(b.len(), 1);
    assert_eq!(bug_line(&out.stderr), format!("leanfast: bug filed: {} ({})", b[0].0, bugs.join(&b[0].0).display()));
    assert_eq!(b[0].1.get("origin").and_then(Json::as_str), Some("client"));
    assert_eq!(b[0].1.get("exit_code").and_then(Json::as_u64), Some(75));
    assert_eq!(fs::read(bugs.join(&b[0].0).join("a.lean")).unwrap(), b"x\n");
}

/// An engine that answers every file with one line naming itself.
struct Standby;

impl lf_core::Engine for Standby {
    fn check(&self, req: &lf_core::CheckRequest, _: &lf_core::CancelToken) -> lf_core::CheckResponse {
        lf_core::CheckResponse::verdict(format!("standby: {}\n", req.file_name).into_bytes(), 0)
    }

    fn check_isolated(&self, req: &lf_core::CheckRequest, _: &lf_core::CancelToken) -> lf_core::CheckResponse {
        lf_core::CheckResponse::verdict(format!("standby, isolated: {}\n", req.file_name).into_bytes(), 0)
    }
}

fn standby_answer(name: &str) -> Ran {
    Ran { stdout: format!("standby: {name}\n"), stderr: String::new(), code: Some(0) }
}

#[test]
fn failover_takes_an_internal_error_or_silence_to_the_next_server_and_files_a_bug() {
    let mut a = Scratch::new();
    let bugs = a.dir.join("bugs");
    a.cfg.bug_dir = Some(bugs.clone());
    let b = Scratch::new();
    let cfg = client_config(
        &a,
        &format!(", \"bug_dir\": \"{}\", \"failover_sockets\": [\"{}\"], \"failover_wait_s\": 0.3", bugs.display(), b.cfg.socket.display()),
    );
    let standby = b.start(Arc::new(Standby));
    let p = a.file("p.lean", "panic\n");
    let run = |wait: u64| {
        let t0 = Instant::now();
        let out = Ran::from(a.patient_client(wait).env("LEANFAST_CONFIG", &cfg).arg(&p).output().unwrap());
        (out, t0.elapsed())
    };

    // The primary panics twice and files its bundle; the standby's verdict is the answer.
    let primary = a.start(Arc::new(FakeEngine::default()));
    let (out, _) = run(5000);
    assert_eq!((out.stdout.as_str(), out.code), (standby_answer("p.lean").stdout.as_str(), Some(0)));
    let line = out.stderr.lines().next().unwrap();
    assert!(line.starts_with(&format!("leanfast: answered by {} after {}: internal error: the engine panicked", b.cfg.socket.display(), a.cfg.socket.display())), "{line}");
    assert!(line.contains("; bug filed: "), "{line}");
    assert_eq!(bundles(&bugs).len(), 1);
    stop(primary);

    // No primary: after failover_wait_s the standby answers.
    let q = a.file("q.lean", "x\n");
    let t0 = Instant::now();
    let out = Ran::from(a.patient_client(5000).env("LEANFAST_CONFIG", &cfg).arg(&q).output().unwrap());
    let took = t0.elapsed();
    assert_eq!(out.stdout, standby_answer("q.lean").stdout);
    assert!(took >= Duration::from_millis(280) && took < Duration::from_secs(4), "{took:?}");
    assert!(out.stderr.contains("did not answer within 0.3 s; bug filed: "), "{out:?}");
    assert_eq!(bundles(&bugs).len(), 2);
    stop(standby);

    // Neither: 75 when the whole wait is over, and one bundle more.
    let (out, took) = run(900);
    assert_eq!(out.code, Some(75));
    assert!(took >= Duration::from_millis(850) && took < Duration::from_secs(5), "{took:?}");
    assert!(out.stderr.starts_with(&format!("leanfast: no verdict: the server at {} did not answer within 0.9 s\n", b.cfg.socket.display())), "{out:?}");
    assert!(bug_line(&out.stderr).contains("these bytes were filed before"), "{out:?}");
    let _ = run;
}

#[test]
fn a_stopped_check_is_an_answer_and_not_failed_over() {
    let a = Scratch::new();
    let b = Scratch::new();
    let cfg = client_config(&a, &format!(", \"failover_sockets\": [\"{}\"], \"failover_wait_s\": 0.3", b.cfg.socket.display()));
    let primary = a.start(Arc::new(FakeEngine::default()));
    let standby = b.start(Arc::new(Standby));
    let f = a.file("m.lean", "sleep 60000\n");
    let child = a.client().env("LEANFAST_CONFIG", &cfg).env("LEANFAST_WAIT_MS", "10000").arg(&f)
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    wait_for("the check to start", || running_ids(&primary).len() == 1);
    leanfastd::control::text(&a.cfg.socket, &Request::Shed).unwrap();
    assert_eq!(wait_out(child), killed(137, "killed: shed"));
    assert_eq!(num(&status(&standby), &["counters", "requests"]), 0);
    stop(primary);
    stop(standby);
}

/// A primary that takes a request, says its check runs, and dies, `times` times.
fn dying_server(socket: &std::path::Path, times: usize) -> thread::JoinHandle<()> {
    let _ = fs::remove_file(socket);
    let l = std::os::unix::net::UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        use std::io::{Read, Write};
        for _ in 0..times {
            let (mut c, _) = l.accept().unwrap();
            let mut head = [0u8; 8];
            c.read_exact(&mut head).unwrap();
            let mut body = vec![0u8; u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize];
            c.read_exact(&mut body).unwrap();
            c.write_all(&Response::Running.encode()).unwrap();
        }
    })
}

#[test]
fn a_file_that_keeps_ending_the_server_goes_once_to_the_next_as_a_suspect() {
    let a = Scratch::new();
    let bugs = a.dir.join("bugs");
    let b = Scratch::new();
    let c = Scratch::new();
    // b is the previous release; c would be the one after it, and is never asked.
    let cfg = client_config(
        &a,
        &format!(
            ", \"bug_dir\": \"{}\", \"failover_sockets\": [\"{}\", \"{}\"], \"failover_wait_s\": 5",
            bugs.display(),
            b.cfg.socket.display(),
            c.cfg.socket.display()
        ),
    );
    let standby = b.start(Arc::new(Standby));
    let after = c.start(Arc::new(Standby));
    let dying = dying_server(&a.cfg.socket, 3);
    let f = a.file("c.lean", "x\n");
    let out = Ran::from(a.patient_client(10_000).env("LEANFAST_CONFIG", &cfg).arg(&f).output().unwrap());
    dying.join().unwrap();
    assert_eq!((out.stdout.as_str(), out.code), ("standby, isolated: c.lean\n", Some(0)), "{out:?}");
    let line = out.stderr.lines().next().unwrap();
    let want = format!("leanfast: answered by {} as a suspect after {}: internal error: the server ended 3 times", b.cfg.socket.display(), a.cfg.socket.display());
    assert!(line.starts_with(&want) && line.contains("; bug filed: "), "{out:?}");
    assert_eq!(bundles(&bugs).len(), 1);
    // The standby ran it isolated (and so alone).
    assert_eq!(b.verdicts(&standby).len(), 1);
    assert_eq!(num(&status(&after), &["counters", "requests"]), 0);

    // Without an answer from the previous release, the first server's answer stands: no third server.
    stop(standby);
    let dying = dying_server(&a.cfg.socket, 3);
    let g = a.file("d.lean", "x\n");
    let out = Ran::from(a.patient_client(1500).env("LEANFAST_CONFIG", &cfg).arg(&g).output().unwrap());
    dying.join().unwrap();
    assert_eq!((out.code, out.stdout.as_str()), (Some(70), ""), "{out:?}");
    assert!(out.stderr.starts_with("leanfast: internal error: the server ended 3 times while this request's check ran"), "{out:?}");
    assert!(out.stderr.contains(&format!("leanfast: handed over to {} as a suspect: ", b.cfg.socket.display())), "{out:?}");
    assert_eq!(num(&status(&after), &["counters", "requests"]), 0);
    stop(after);
}

#[test]
fn a_crash_answer_goes_once_to_the_previous_release_as_a_suspect() {
    let mut a = Scratch::new();
    let text = "x\nthe crasher\n";
    // A server before this one crashed while it ran these bytes alone.
    let hash = lf_core::identity::Key::of_contents(text.as_bytes());
    let record = |json: String| {
        let mut b = json.into_bytes();
        b.resize(leanfastd::crashlog::RECORD - 1, b' ');
        b.push(b'\n');
        b
    };
    let mut journal = record("{\"pid\":999999,\"state\":\"running\",\"footprint\":0,\"at_ms\":1}".into());
    journal.extend(record(format!(
        "{{\"id\":4,\"hash\":\"{}\",\"file\":\"c.lean\",\"start_ms\":1,\"solo\":true,\"solo_ended\":false,\"mem\":0,\"peak\":0,\"thread\":null,\"thread_peak\":0}}",
        hash.hex()
    )));
    fs::create_dir_all(&a.cfg.store).unwrap();
    fs::write(leanfastd::crashlog::journal_file(&a.cfg.store), journal).unwrap();
    a.cfg.bug_dir = None;
    let b = Scratch::new();
    let cfg = client_config(&a, &format!(", \"failover_sockets\": [\"{}\"], \"failover_wait_s\": 5", b.cfg.socket.display()));
    let primary = a.start(Arc::new(FakeEngine::default()));
    let standby = b.start(Arc::new(Standby));
    let f = a.file("c.lean", text);
    let out = Ran::from(a.client().env("LEANFAST_CONFIG", &cfg).arg(&f).output().unwrap());
    assert_eq!((out.stdout.as_str(), out.code), ("standby, isolated: c.lean\n", Some(0)), "{out:?}");
    let want = format!("leanfast: answered by {} as a suspect after {}: killed: crashed the server", b.cfg.socket.display(), a.cfg.socket.display());
    assert!(out.stderr.starts_with(&want), "{out:?}");
    // Without a previous release the crash answer is the answer.
    stop(standby);
    let lone = client_config(&a, "");
    let out = Ran::from(a.client().env("LEANFAST_CONFIG", &lone).arg(&f).output().unwrap());
    assert_eq!(out.code, None, "{out:?}");
    assert!(out.stderr.starts_with("leanfast: killed: crashed the server"), "{out:?}");
    stop(primary);
}

#[test]
fn sigterm_ends_the_client_at_once_and_cancels_its_check() {
    let s = Scratch::new();
    let server = s.start(Arc::new(FakeEngine::default()));
    let f = s.file("m.lean", "sleep 60000\n");
    let mut child = s.spawn(&[&f]);
    wait_for("the check to start", || running_ids(&server).len() == 1);
    let t0 = Instant::now();
    // SAFETY: a signal to our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let st = child.wait().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(st.signal(), Some(libc::SIGTERM));
    wait_for("the check to be cancelled", || running_ids(&server).is_empty());
    stop(server);
}

/// A server whose footprint is `base` plus what the threads of the checks still running hold.
fn summing_server(s: &Scratch, base: u64) -> (leanfastd::Server, Arc<FakeEngine>) {
    let engine = Arc::new(FakeEngine::default());
    let e = engine.clone();
    let opts = counting_threads(&engine, ServerOptions { footprint: Arc::new(move || Some(base + e.own_total())), ..ServerOptions::default() });
    (s.start_with(engine.clone(), opts), engine)
}

/// The box's proportions at a quarter: soft 10, hard 12, abort 14 "GB"; shared lane 6, solo 13.
fn lanes_box(s: &mut Scratch) {
    s.cfg.concurrency = 16;
    s.cfg.memory_soft_bytes = 10_000 * MB;
    s.cfg.memory_hard_bytes = 12_000 * MB;
    s.cfg.memory_abort_bytes = 14_000 * MB;
    s.cfg.memory_check_bytes = 6000 * MB;
    s.cfg.memory_solo_bytes = 13_000 * MB;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.memory_drain_s = 20.0;
}

/// Waits for every client; a server that leaves is followed by the next. The number of servers that left.
fn answer_all(s: &Scratch, first: leanfastd::Server, next: &dyn Fn() -> leanfastd::Server, clients: &mut [Option<std::process::Child>], outs: &mut [Option<Ran>]) -> (u32, leanfastd::Server) {
    let mut server = first;
    let mut left = 0;
    let t0 = Instant::now();
    while outs.iter().any(Option::is_none) {
        assert!(t0.elapsed() < Duration::from_secs(150), "clients still waiting after 150 s");
        if s.left.load(SeqCst) != 0 {
            server.join();
            s.left.store(0, SeqCst);
            left += 1;
            server = next();
        }
        for (c, o) in clients.iter_mut().zip(outs.iter_mut()) {
            if o.is_none() && c.as_mut().unwrap().try_wait().unwrap().is_some() {
                *o = Some(wait_out(c.take().unwrap()));
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    (left, server)
}

/// Fourteen heavy checks that together hold far more than the abort limit (each 1.7 "GB" at its end,
/// 24 together, abort 14): every one is answered, with its verdict or 137 for memory, and the server
/// leaves at most once on the way.
#[test]
fn fourteen_heavy_checks_past_the_abort_limit_together_are_all_answered_with_at_most_one_restart() {
    let mut s = Scratch::new();
    lanes_box(&mut s);
    let base = 500 * MB;
    let texts: Vec<String> = (0..14).map(|i| format!("sleep 3000 own={} owngrow={}\n-- {i}\n", 200 * MB, MB / 2)).collect();
    let names: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("heavy{i}.lean"), t)).collect();
    let (first, _) = summing_server(&s, base);
    let mut clients: Vec<Option<std::process::Child>> = names.iter().map(|n| Some(s.patient_client(60_000).arg(n).spawn().unwrap())).collect();
    let mut outs: Vec<Option<Ran>> = names.iter().map(|_| None).collect();
    let (left, last) = answer_all(&s, first, &|| summing_server(&s, base).0, &mut clients, &mut outs);
    let mut memory = 0;
    for ((out, name), text) in outs.into_iter().map(Option::unwrap).zip(&names).zip(&texts) {
        if out.code == Some(137) {
            assert!(out.stdout.is_empty() && out.stderr.starts_with("leanfast: killed: memory"), "{name}: {out:?}");
            memory += 1;
        } else {
            assert_eq!(out, answered(name, text), "{name}");
        }
    }
    assert!(left <= 1, "the server left {left} times");
    let st = status(&last);
    eprintln!("lanes test: left {left}, answered 137 {memory}, sheds {}, check-limit stops {}", num(&st, &["memory", "sheds"]), num(&st, &["memory", "check_limit_cancels"]));
    stop(last);
}

/// Soak rc6: requests that were queued (not running) at memory exits were answered "internal error:
/// the server ended 3 times while it had this request". A server that leaves for memory on purpose
/// says "retry" to what it had; that never counts against a request, however often.
#[test]
fn a_request_queued_through_several_memory_exits_is_answered_in_the_end() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 1;
    s.cfg.memory_abort_bytes = 4000;
    s.cfg.memory_poll_ms = 20;
    let x = s.file("x.lean", "x\n");
    let mut queued = None;
    let mut runners = Vec::new();
    for round in 0..4 {
        let (server, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
        let r = s.file(&format!("r{round}.lean"), &format!("sleep 60000\n-- {round}\n"));
        runners.push(s.patient_client(60_000).arg(&r).spawn().unwrap());
        wait_for("a runner to run", || running_files(&server).len() == 1);
        if queued.is_none() {
            queued = Some(s.patient_client(60_000).arg(&x).spawn().unwrap());
        }
        wait_for("x to queue", || num(&status(&server), &["queued"]) >= 1);
        footprint.store(5000 + PAST_ABORT_MARGIN, SeqCst);
        wait_for("the server to leave", || s.left.load(SeqCst) != 0);
        server.join();
        s.left.store(0, SeqCst);
    }
    let (last, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::quick()), ServerOptions::default());
    assert_eq!(wait_out(queued.unwrap()), answered("x.lean", "x\n"));
    stop(last);
    runners.into_iter().for_each(|c| drop(wait_out(c)));
}

/// Soak rc6: with transport "auto", a client whose server left for memory found the socket gone, sent
/// its request through the spool while the leaving server's `alive` was still fresh, and saw the next
/// server's start there as "another server took over", a server end; after three exits: "internal
/// error: the server ended 3 times" (the next server had removed the restart sign). The record of
/// restarts names the servers that left on purpose by process id: such an end does not count.
#[test]
fn with_transport_auto_servers_that_left_for_memory_do_not_count_as_ends_of_a_request() {
    let s = Scratch::new();
    let spool = s.cfg.spool.clone().unwrap();
    for d in ["req", "rep"] {
        fs::create_dir_all(spool.join(d)).unwrap();
    }
    let pid = std::process::id();
    // as the server writes it: whole, by a rename
    let alive = |start: u64| {
        fs::write(spool.join("alive.tmp"), format!("{pid} {start}")).unwrap();
        fs::rename(spool.join("alive.tmp"), spool.join("alive")).unwrap();
    };
    let x = s.file("x.lean", "x\n");
    let mut c = s.patient_client(60_000);
    c.env("LEANFAST_TRANSPORT", "auto").env("LEANFAST_SPOOL", &spool).arg(&x);
    // Four servers in turn leave for memory (this process's id, as a server's), the next one removing
    // the restart sign as it starts; each time the request waits in the spool of the one leaving.
    let reqs = || fs::read_dir(spool.join("req")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "req")).count();
    // server 1 has left for memory (its socket is gone) and its `alive` is still fresh
    lf_core::restart::record(&s.cfg.socket, "memory", "footprint over the abort limit", Some(1));
    alive(1);
    let client = c.spawn().unwrap();
    for server in 1..5 {
        // the request goes to its spool, after its record
        let t0 = Instant::now();
        while reqs() == 0 {
            assert!(t0.elapsed() < Duration::from_secs(10), "no request in the spool");
            thread::sleep(Duration::from_millis(2));
        }
        // seen alive with the request for over a second: as a heartbeat
        thread::sleep(Duration::from_millis(1200));
        // the next server starts (it removes the restart sign) and, at once, leaves for memory too;
        // its record comes after the client saw the change (it takes its request back)
        lf_core::restart::clear(Some(&s.cfg.socket), Some(&spool));
        alive(server + 1);
        while reqs() != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        lf_core::restart::record(&s.cfg.socket, "memory", "footprint over the abort limit", Some(1));
    }
    let server = s.start(Arc::new(FakeEngine::quick()));
    assert_eq!(wait_out(client), answered("x.lean", "x\n"));
    stop(server);
}

/// After a server left for memory with checks in flight, the next one takes those checks in again
/// one, then two, then four at a time, and then as usual: no resend storm. All are answered as usual.
#[test]
fn checks_in_flight_at_a_memory_exit_are_taken_in_again_one_two_four_at_a_time() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 8;
    s.cfg.memory_abort_bytes = 4000;
    s.cfg.memory_poll_ms = 20;
    // Each runs long enough for all seven to be seen running together on a loaded machine.
    let texts: Vec<String> = (0..7).map(|i| format!("sleep 2000\n-- {i}\n")).collect();
    let names: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("c{i}.lean"), t)).collect();
    let (first, footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    let clients: Vec<std::process::Child> = names.iter().map(|n| s.patient_client(30_000).arg(n).spawn().unwrap()).collect();
    wait_for("all seven to run", || running_files(&first).len() == 7);
    footprint.store(5000 + PAST_ABORT_MARGIN, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    first.join();
    let (next, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
    // (stage, checks running) as one status shows them, until all seven have been answered here.
    let mut seen: Vec<(u64, usize)> = Vec::new();
    let t0 = Instant::now();
    while num(&status(&next), &["answers", "engine"]) < 7 {
        assert!(t0.elapsed() < Duration::from_secs(30), "{seen:?}");
        let st = status(&next);
        let stage = num(&st, &["memory", "lanes", "stage"]);
        let running = st.get("checks").unwrap().as_arr().unwrap().iter().filter(|c| c.get("state").unwrap().as_str() == Some("running")).count();
        seen.push((stage, running));
        thread::sleep(Duration::from_millis(5));
    }
    for (stage, running) in &seen {
        assert!(*stage == 0 || *running as u64 <= *stage, "{seen:?}");
    }
    let mut stages: Vec<u64> = seen.iter().map(|(st, _)| *st).collect();
    stages.dedup();
    assert_eq!(stages.first(), Some(&1), "{seen:?}");
    assert!(stages.windows(2).all(|w| w[1] == 0 || w[1] > w[0]), "{seen:?}");
    assert!(stages.contains(&2) || stages.contains(&4), "{seen:?}");
    assert_eq!(num(&status(&next), &["memory", "lanes", "stage"]), 0);
    for ((c, name), text) in clients.into_iter().zip(&names).zip(&texts) {
        assert_eq!(wait_out(c), answered(name, text), "{name}");
    }
    stop(next);
}

/// A check in flight at two memory exits runs alone in the solo lane in the third server, the checks
/// behind it waiting; in flight alone at a third exit it is the culprit: the fourth server answers it
/// 137 "killed: memory, N GB, culprit" at once, quarantines it and files a bundle, and the bystander is
/// answered as usual.
/// A check over the shared lane's limit is requeued to the solo lane. The solo lane is one check with
/// its memory reserved, not an empty machine: with long runners still running it starts as soon as the
/// footprint and its reservation fit under the soft limit, and small checks keep starting beside it.
#[test]
fn a_solo_requeue_starts_beside_long_runners_and_small_checks_keep_being_answered() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_check_bytes = 1000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_solo_bytes = 10_000 * MB;
    s.cfg.memory_solo_auto = false;
    s.cfg.memory_soft_bytes = 8000 * MB;
    s.cfg.memory_hard_bytes = 9000 * MB;
    let engine = Arc::new(FakeEngine::default());
    let (server, base) = with_base_footprint(&s, engine.clone());
    base.store(2000 * MB, SeqCst);
    let runners: Vec<_> = (0..2).map(|i| s.spawn(&[&s.file(&format!("r{i}.lean"), &format!("sleep 60000\n-- r{i}\n"))])).collect();
    wait_for("the runners to start", || running_ids(&server).len() == 2);
    let big_text = format!("sleep 4000 own={}\n-- big\n", 2000 * MB);
    let big = s.spawn(&[&s.file("big.lean", &big_text)]);
    let t0 = Instant::now();
    wait_for("big in the solo lane, running beside the runners", || {
        let st = status(&server);
        st.get("memory").unwrap().get("lanes").unwrap().get("solo_running").and_then(Json::as_u64).is_some()
    });
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    assert_eq!(running_ids(&server).len(), 3, "the runners still run");
    // small checks are answered while the solo check runs
    for i in 0..5 {
        let text = format!("x{i}\n");
        assert_eq!(s.run(&[&s.file(&format!("small{i}.lean"), &text)]), answered(&format!("small{i}.lean"), &text));
    }
    assert!(status(&server).get("memory").unwrap().get("lanes").unwrap().get("solo_running").and_then(Json::as_u64).is_some());
    assert_eq!(wait_out(big), answered("big.lean", &big_text));
    stop(server);
    for r in runners {
        let _ = wait_out(r);
    }
}

/// A queued solo check that does not fit under the soft limit holds back heavy work after
/// SOLO_WAIT_BOUND, never small checks; status says why it waits and since when.
#[test]
fn a_solo_check_that_waits_for_memory_never_holds_back_small_checks() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_check_bytes = 1500 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_solo_bytes = 10_000 * MB;
    s.cfg.memory_solo_auto = false;
    s.cfg.memory_soft_bytes = 9500 * MB;
    s.cfg.memory_hard_bytes = 20_000 * MB;
    let engine = Arc::new(FakeEngine::default());
    let (server, base) = with_base_footprint(&s, engine.clone());
    base.store(8000 * MB, SeqCst);
    let runner = s.spawn(&[&s.file("r.lean", &format!("sleep 60000 own={}\n-- r\n", 1200 * MB))]);
    // admitted is not yet running in the engine: wait until its memory is in the footprint (on a loaded
    // machine its thread can start later than big's, and big's reservation would then fit at once)
    wait_for("the runner to hold its memory", || num(&status(&server), &["memory", "footprint_bytes"]) == 9200 * MB);
    // Its need is 4000 MB, or twice that when a poll saw its threads before they had touched
    // anything (on a loaded machine) and it counts as growing: either way it fits beside the runner
    // once the memory comes back, and not before.
    let big_text = format!("sleep 60000 own={}\n-- big\n", 4000 * MB);
    let big = s.spawn(&[&s.file("big.lean", &big_text)]);
    // stopped over the shared lane's limit, requeued solo: 8000 + 1200 + 4000 MB do not fit under 9500
    wait_for("big to wait in the solo lane", || {
        let st = status(&server);
        st.get("memory").unwrap().get("lanes").unwrap().get("solo_wait_reason").and_then(Json::as_str).is_some_and(|w| w.starts_with("memory"))
    });
    for i in 0..3 {
        let text = format!("x{i}\n");
        assert_eq!(s.run(&[&s.file(&format!("small{i}.lean"), &text)]), answered(&format!("small{i}.lean"), &text));
    }
    let st = status(&server);
    assert!(st.get("memory").unwrap().get("lanes").unwrap().get("solo_wait_s").and_then(Json::as_f64).is_some());
    // memory comes back: it starts beside the runner
    base.store(0, SeqCst);
    wait_for("big to start in the solo lane", || {
        status(&server).get("memory").unwrap().get("lanes").unwrap().get("solo_running").and_then(Json::as_u64).is_some()
    });
    assert_eq!(running_ids(&server).len(), 2);
    stop(server);
    let _ = wait_out(big);
    let _ = wait_out(runner);
}

/// A heavy-lane check starts only while the footprint as it is plus its need fit under the soft limit:
/// memory that shared-lane checks hold counts (soak 3: heavy work admitted beside a 15 GB shared
/// check). Small checks are answered meanwhile; once memory comes back it starts. The heavy lane here:
/// in flight at a memory exit of the server before, with its peak of 3 GB as its need.
#[test]
fn a_heavy_check_waits_while_the_footprint_and_its_need_are_over_the_soft_limit() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 8;
    s.cfg.memory_poll_ms = 20;
    s.cfg.memory_check_bytes = 20_000 * MB;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_solo_bytes = 20_000 * MB;
    s.cfg.memory_solo_auto = false;
    s.cfg.memory_soft_bytes = 9500 * MB;
    s.cfg.memory_hard_bytes = 20_000 * MB;
    s.cfg.memory_abort_bytes = 12_000 * MB;
    let cand_text = format!("sleep 60000 own={}\n-- cand\n", 3000 * MB);
    let cand = s.file("cand.lean", &cand_text);
    // the server before: cand runs at 3 GB, the footprint passes the abort limit, the server leaves
    {
        let engine = Arc::new(FakeEngine::default());
        let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
        wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 10);
        let gone = s.client().env("LEANFAST_WAIT_MS", "0").arg(&cand).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        wait_for("cand to run", || running_files(&server) == ["cand.lean"]);
        footprint.store(3100 * MB, SeqCst);
        wait_for("cand's figure", || status(&server).get("checks").unwrap().as_arr().unwrap().iter().any(|c| c.get("mem_thread_bytes").and_then(Json::as_u64) == Some(3000 * MB)));
        footprint.store(13_000 * MB, SeqCst);
        wait_for("the server to leave", || s.left.load(SeqCst) != 0);
        server.join();
        s.left.store(0, SeqCst);
        let _ = wait_out(gone);
    }
    let engine = Arc::new(FakeEngine::default());
    let (server, base) = with_base_footprint(&s, engine.clone());
    base.store(1500 * MB, SeqCst);
    wait_for("the idle footprint", || num(&status(&server), &["memory", "lanes", "idle_base_bytes"]) == 1500 * MB);
    // four shared-lane checks hold 1.4 GB each
    let holders: Vec<_> =
        (0..4).map(|i| s.spawn(&[&s.file(&format!("h{i}.lean"), &format!("sleep 60000 own={}\n-- h{i}\n", 1400 * MB))])).collect();
    wait_for("the holders to hold", || num(&status(&server), &["memory", "footprint_bytes"]) == (1500 + 4 * 1400) * MB);
    // 7.1 GB held + its need of 3 GB > 9.5 GB: it waits in the heavy lane
    let child = s.spawn(&[&cand]);
    let row = |server: &leanfastd::Server| {
        let st = status(server);
        st.get("checks").unwrap().as_arr().unwrap().iter().find(|c| c.get("file").unwrap().as_str() == Some("cand.lean")).cloned()
    };
    wait_for("cand to wait in the heavy lane", || {
        row(&server).is_some_and(|r| r.get("lane").and_then(Json::as_str) == Some("heavy") && r.get("state").and_then(Json::as_str) == Some("queued"))
    });
    for i in 0..3 {
        let text = format!("x{i}\n");
        assert_eq!(s.run(&[&s.file(&format!("small{i}.lean"), &text)]), answered(&format!("small{i}.lean"), &text));
    }
    let r = row(&server).unwrap();
    assert_eq!((r.get("state").and_then(Json::as_str), num(&r, &["need_bytes"]) >= 3000 * MB), (Some("queued"), true), "{r}");
    // memory comes back (5.6 + 3 GB fit): it starts
    base.store(0, SeqCst);
    wait_for("cand to start in the heavy lane", || row(&server).is_some_and(|r| r.get("state").and_then(Json::as_str) == Some("running")));
    stop(server);
    let _ = wait_out(child);
    for h in holders {
        let _ = wait_out(h);
    }
}

#[test]
fn a_check_at_two_memory_exits_runs_solo_and_at_a_third_is_the_culprit() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_abort_bytes = 4000 * MB;
    s.cfg.memory_poll_ms = 20;
    let bugs = s.dir.join("bugs");
    s.cfg.bug_dir = Some(bugs.clone());
    let x = s.file("x.lean", &format!("sleep 60000 own={}\n-- x\n", 2000 * MB));
    let lane_of = |server: &leanfastd::Server, file: &str| {
        let st = status(server);
        let rows = st.get("checks").unwrap().as_arr().unwrap();
        rows.iter().find(|c| c.get("file").unwrap().as_str() == Some(file)).map(|c| c.get("lane").and_then(Json::as_str).unwrap_or("shared").to_string())
    };
    // Waited on in the third server's turn; an Option, as clippy cannot follow that through the loop.
    let mut client = Some(s.patient_client(60_000).arg(&x).spawn().unwrap());
    let mut lanes = Vec::new();
    for _ in 0..3 {
        let engine = Arc::new(FakeEngine::default());
        let (server, footprint) = with_fake_footprint(&s, engine.clone(), counting_threads(&engine, ServerOptions::default()));
        wait_for("x to run", || running_files(&server) == ["x.lean"]);
        lanes.push(lane_of(&server, "x.lean").unwrap());
        if lanes.len() == 3 {
            // Its memory is reserved, not the machine: what arrives and fits beside it runs.
            let y = s.file("y.lean", "y\n");
            let by = s.patient_client(60_000).arg(&y).spawn().unwrap();
            assert_eq!(wait_out(by), answered("y.lean", "y\n"));
            assert_eq!(running_files(&server), ["x.lean"]);
            assert!(status(&server).get("memory").unwrap().get("lanes").unwrap().get("solo_running").and_then(Json::as_u64).is_some());
            footprint.store(5000 * MB + PAST_ABORT_MARGIN, SeqCst);
            wait_for("the server to leave", || s.left.load(SeqCst) != 0);
            server.join();
            s.left.store(0, SeqCst);
            let (last, _footprint) = with_fake_footprint(&s, Arc::new(FakeEngine::default()), ServerOptions::default());
            let out = wait_out(client.take().unwrap());
            assert_eq!((out.code, out.stdout.as_str()), (Some(137), ""), "{out:?}");
            assert!(out.stderr.starts_with("leanfast: killed: memory, ") && out.stderr.contains(" GB, culprit"), "{out:?}");
            assert_eq!(lanes, ["shared", "heavy", "solo"]);
            assert_eq!(num(&status(&last), &["quarantine", "added"]), 1);
            assert_eq!(fs::read_dir(&bugs).unwrap().flatten().count(), 1);
            stop(last);
            return;
        }
        footprint.store(5000 * MB + PAST_ABORT_MARGIN, SeqCst);
        wait_for("the server to leave", || s.left.load(SeqCst) != 0);
        server.join();
        s.left.store(0, SeqCst);
    }
}

/// Soak rc9b (lf-bench-7, 04:59): thirteen mid-size checks grew together (0.5 GB/s) from the soft limit
/// to the abort limit. None held a quarter of the footprint, so none was stopped until the abort was
/// near; the one stopped then ignored its cancel and was given up over the hard limit, which drained
/// the server, and during the drain no further check was stopped: the abort limit ended it. Over the
/// hard limit, or with the abort limit in sight, checks are stopped one at a time (each requeued),
/// waiting for each to let go of its memory, and the server never leaves while one can be stopped:
/// every check is answered with its verdict in this server.
#[test]
fn mid_size_checks_growing_together_toward_the_abort_limit_are_stopped_one_by_one_and_the_server_stays() {
    let mut s = Scratch::new();
    lanes_box(&mut s);
    // as on lf-bench-7: most of the footprint is memory no running check holds, and the abort limit
    // is well above the hard one (soft 10, hard 12, abort 26 "GB")
    s.cfg.memory_abort_bytes = 26_000 * MB;
    s.cfg.cancel_grace_s = 0.3;
    s.cfg.memory_kill_wait_s = 0.0;
    let base = 6000 * MB;
    // 12 checks of 300 "MB" growing by 60 MB/s each for 20 s: the hard limit after about 3 s, the
    // abort limit after about 18 s; none holds a quarter of the footprint, or 1 GB before 12 s
    let mut texts: Vec<String> = (0..12).map(|i| format!("sleep 20000 own={} owngrow={}\n-- {i}\n", 300 * MB, 60 * MB / 1000)).collect();
    // and, started last, the fastest grower, which ignores its cancel: given up, it keeps its memory
    // for 9 s
    texts.push(format!("hang 9000 own={} owngrow={}\n", 300 * MB, 120 * MB / 1000));
    let names: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("mid{i}.lean"), t)).collect();
    // `summing_server`'s footprint, with the base in it (`counting_threads` sets one without)
    let start = || {
        let engine = Arc::new(FakeEngine::default());
        let e = engine.clone();
        let opts = ServerOptions { footprint: Arc::new(move || Some(base + e.own_total())), ..counting_threads(&engine, ServerOptions::default()) };
        s.start_with(engine, opts)
    };
    let first = start();
    let mut clients: Vec<Option<std::process::Child>> = Vec::new();
    for (i, n) in names.iter().enumerate() {
        if i + 1 == names.len() {
            wait_for("the others to run", || running_files(&first).len() == names.len() - 1);
            thread::sleep(Duration::from_millis(500));
        }
        clients.push(Some(s.patient_client(150_000).arg(n).spawn().unwrap()));
    }
    let mut outs: Vec<Option<Ran>> = names.iter().map(|_| None).collect();
    let (left, last) = answer_all(&s, first, &start, &mut clients, &mut outs);
    let st = status(&last);
    eprintln!("mid-size test: left {left}, sheds {}, check-limit stops {}", num(&st, &["memory", "sheds"]), num(&st, &["memory", "check_limit_cancels"]));
    for ((out, name), text) in outs.into_iter().map(Option::unwrap).zip(&names).zip(&texts) {
        assert_eq!(out, answered(name, text), "{name}");
    }
    assert_eq!(left, 0, "the server left");
    assert!(num(&st, &["memory", "sheds"]) >= 2, "{st}");
    stop(last);
}

/// rc9/rc9b soaks: 51 of 54 timeouts where stock answered were retries that never ran again. At each
/// memory exit every check in flight (11-13) was struck, and the next server re-admitted them in stages
/// behind each other and behind new work, until their clients' deadlines. Now only what drove the exit
/// is struck; the checks in flight beside it start again at once in the next server, ahead of new work,
/// with a "progress" line when admitted and when started, and every request is answered.
#[test]
fn at_a_memory_exit_only_the_grower_is_a_suspect_and_the_innocent_checks_restart_at_once() {
    let mut s = Scratch::new();
    lanes_box(&mut s);
    let base = Arc::new(AtomicU64::new(1000 * MB));
    let start = || {
        let engine = Arc::new(FakeEngine::default());
        let (e, b) = (engine.clone(), base.clone());
        let opts = ServerOptions { footprint: Arc::new(move || Some(b.load(SeqCst) + e.own_total())), ..counting_threads(&engine, ServerOptions::default()) };
        s.start_with(engine, opts)
    };
    // five heavy checks that hold still, and one that grows fast
    let mut texts: Vec<String> = (0..5).map(|i| format!("sleep 6000 own={}\n-- {i}\n", 1500 * MB)).collect();
    texts.push(format!("sleep 8000 own={} owngrow={}\n", 500 * MB, 200 * MB / 1000));
    let names: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("heavy{i}.lean"), t)).collect();
    let first = start();
    let clients: Vec<std::process::Child> = names.iter().map(|n| s.patient_client(60_000).arg(n).spawn().unwrap()).collect();
    wait_for("all to run", || running_files(&first).len() == names.len());
    // the others hold still and the grower has shown its growth (over the rate window); then memory
    // nobody's checks hold takes the footprint over the abort limit: the server leaves with all six
    // in flight
    thread::sleep(Duration::from_millis(2500));
    base.store(14_000 * MB, SeqCst);
    wait_for("the server to leave", || s.left.load(SeqCst) != 0);
    first.join();
    s.left.store(0, SeqCst);
    base.store(1000 * MB, SeqCst);
    let t0 = Instant::now();
    let next = start();
    // the grower alone is a memory suspect
    let suspects = || fs::read_to_string(s.cfg.store.join("suspects.json")).unwrap_or_default();
    wait_for("the next server's suspects", || suspects().contains("heavy5.lean"));
    assert!(!(0..5).any(|i| suspects().contains(&format!("heavy{i}.lean"))), "{}", suspects());
    // the five innocent checks start again at once (they were all in stages, one at a time, before)
    wait_for("the innocent checks to run again", || names[..5].iter().all(|n| running_files(&next).iter().any(|f| f.ends_with(n.rsplit('/').next().unwrap()))));
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(4), "the innocent checks took {took:?} to run again");
    for ((c, name), text) in clients.into_iter().zip(&names).zip(&texts) {
        assert_eq!(wait_out(c), answered(name, text), "{name}");
    }
    assert!(t0.elapsed() < Duration::from_secs(30));
    stop(next);
    let v = s.with_progress_on_disk();
    let progress = files_with(&v, "progress");
    assert_eq!(progress.len(), names.len(), "{v:?}");
    assert!(v.iter().any(|l| l.get("reason").and_then(Json::as_str).is_some_and(|r| r.starts_with("retry started"))), "{v:?}");
    assert_eq!(files_with(&v, "engine").len(), names.len(), "{v:?}");
    // every answer says the most its check held and the threshold it would have been stopped at
    for l in v.iter().filter(|l| l.get("path").and_then(Json::as_str) == Some("engine")) {
        let (peak, at) = (l.get("mem_own_peak_mb").and_then(Json::as_f64), l.get("mem_stop_at_mb").and_then(Json::as_f64));
        assert!(peak.is_some_and(|p| p >= 500.0) && at.is_some_and(|a| a > 5000.0), "{l}");
    }
}

/// abortfix (soaks rc9, rc9b: in none of 8 memory exits had the fastest-growing check been stopped).
/// One check grows at 1.5 GB/s from the soft limit toward the abort limit beside five that hold
/// still: it is stopped (and its memory comes back) before the footprint reaches the abort limit, the
/// server does not leave, and every request is answered, the grower's by its run again in the server.
/// The figures are the allocator's live bytes per check, as with lr-alloc.
#[test]
fn a_check_growing_fast_from_the_soft_limit_is_stopped_and_reclaimed_and_the_server_does_not_leave() {
    let mut s = Scratch::new();
    lanes_box(&mut s);
    let engine = Arc::new(FakeEngine::default());
    let (e, f) = (engine.clone(), engine.clone());
    // live bytes per check: what the scripted check holds while it runs, 0 once it has ended
    let live = leanfastd::LiveBytes {
        read: Arc::new(move |tag| e.thread_memory().unwrap_or_default().iter().find(|(id, _)| *id == tag).map_or(0, |(_, b)| *b)),
        release: Arc::new(|_| {}),
    };
    let peak = Arc::new(AtomicU64::new(0));
    let p = peak.clone();
    let opts = ServerOptions {
        live_bytes: Some(live),
        footprint: Arc::new(move || {
            let fp = 1000 * MB + f.own_total();
            p.fetch_max(fp, SeqCst);
            Some(fp)
        }),
        ..counting_threads(&engine, ServerOptions::default())
    };
    let server = s.start_with(engine.clone(), opts);
    // five that hold still: 1 GB + 5 x 1.8 GB = the soft limit of 10 GB
    let mut texts: Vec<String> = (0..5).map(|i| format!("sleep 6000 own={}\n-- {i}\n", 1800 * MB)).collect();
    let names: Vec<String> = texts.iter().enumerate().map(|(i, t)| s.file(&format!("flat{i}.lean"), t)).collect();
    let clients: Vec<std::process::Child> = names.iter().map(|n| s.patient_client(60_000).arg(n).spawn().unwrap()).collect();
    wait_for("the flat checks to run", || running_files(&server).len() == names.len());
    // then one growing at 1.5 GB/s: the abort limit (14 GB) in under 3 s
    let grower = format!("sleep 3000 own=0 owngrow={}\n-- grower\n", 1536 * MB / 1000);
    let gname = s.file("grower.lean", &grower);
    let gclient = s.patient_client(60_000).arg(&gname).spawn().unwrap();
    texts.push(grower.clone());
    wait_for("the grower to be stopped", || num(&status(&server), &["memory", "sheds"]) >= 1);
    // its memory comes back: under the soft limit again with the five still running
    wait_for("the grower's memory back", || num(&status(&server), &["memory", "footprint_bytes"]) < 10_500 * MB);
    assert!(running_files(&server).len() >= names.len(), "{}", status(&server));
    for (c, name) in clients.into_iter().zip(&names) {
        assert_eq!(wait_out(c), answered(name, &texts[names.iter().position(|n| n == name).unwrap()]), "{name}");
    }
    assert_eq!(wait_out(gclient), answered(&gname, &grower));
    assert_eq!(s.left.load(SeqCst), 0, "the server left");
    let st = status(&server);
    assert!(peak.load(SeqCst) < 14_000 * MB, "the footprint reached {} MB", peak.load(SeqCst) >> 20);
    assert_eq!((num(&st, &["memory", "exits", "cutting"]), num(&st, &["memory", "exits", "idle"])), (0, 0), "{st}");
    assert!(num(&st, &["memory", "retries"]) >= 1, "{st}");
    stop(server);
    let v = s.verdicts_on_disk();
    assert!(v.iter().all(|l| !l.get("events").and_then(Json::as_arr).is_some_and(|e| e.iter().any(|x| x.as_str() == Some("exit_cut")))), "{v:?}");
}

/// rc9g/rc9h, lf-bench: 5b35e alone (shared and solo lanes 50 GB, hard limit 54 GB) rose in bursts:
/// 0.4 -> 7 -> 11 GB, down to 3, up again, and a short burst to 29 GB before it settled. The early stop
/// projected each burst over a stop latency of 15.2 s ("grows by 2472 MB/s ... would take it over the
/// hard limit"), stopped it on every attempt and in the solo lane, and it was never answered; rc9e
/// answered it in one attempt. The only check running is never stopped on a projection: only the hard
/// and abort limits apply to it. It is answered in one attempt.
#[test]
fn a_check_alone_that_bursts_toward_the_hard_limit_is_not_stopped_on_a_projection() {
    let mut s = Scratch::new();
    s.cfg.concurrency = 4;
    s.cfg.memory_soft_bytes = 40 << 30;
    s.cfg.memory_hard_bytes = 54 << 30;
    s.cfg.memory_abort_bytes = 60 << 30;
    s.cfg.memory_check_bytes = 50 << 30;
    s.cfg.memory_check_auto = false;
    s.cfg.memory_solo_bytes = 50 << 30;
    s.cfg.memory_poll_ms = 20;
    s.cfg.shed_cooldown_ms = 100;
    s.cfg.memory_release_wait_s = 0.3;
    s.cfg.cancel_grace_s = 10.0;
    let engine = Arc::new(FakeEngine::default());
    // its live bytes by the time since its first reading: the shape of 5b35e, a tenth as long
    let started: Arc<std::sync::Mutex<std::collections::HashMap<u64, Instant>>> = Arc::default();
    let profile = |t: f64| -> f64 {
        let gb = |x: f64| x * (1u64 << 30) as f64;
        let ramp = |a: f64, b: f64, t0: f64, t1: f64, t: f64| a + (b - a) * ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
        gb(match t {
            t if t < 1.0 => ramp(0.4, 7.0, 0.0, 1.0, t),
            t if t < 1.5 => ramp(7.0, 11.0, 1.0, 1.5, t),
            t if t < 2.0 => 3.0,
            t if t < 3.0 => ramp(3.0, 12.0, 2.0, 3.0, t),
            // the burst: 12 -> 29 GB in 0.7 s (2.4 GB/s), held briefly
            t if t < 3.7 => ramp(12.0, 29.0, 3.0, 3.7, t),
            t if t < 4.0 => 29.0,
            _ => 14.0,
        })
    };
    let st = started.clone();
    let live = leanfastd::LiveBytes {
        read: Arc::new(move |tag| {
            let t0 = *st.lock().unwrap().entry(tag).or_insert_with(Instant::now);
            profile(t0.elapsed().as_secs_f64()) as u64
        }),
        release: Arc::new(|_| {}),
    };
    let st = started.clone();
    let opts = ServerOptions {
        live_bytes: Some(live),
        footprint: Arc::new(move || {
            let m = st.lock().unwrap();
            Some((1u64 << 30) + m.values().map(|t0| profile(t0.elapsed().as_secs_f64()) as u64).sum::<u64>())
        }),
        ..counting_threads(&engine, ServerOptions::default())
    };
    let server = s.start_with(engine.clone(), opts);
    let text = "sleep 5000\n-- 5b35e\n";
    let f = s.file("five_full.lean", text);
    let out = wait_out(s.patient_client(60_000).arg(&f).spawn().unwrap());
    assert_eq!(out, answered("five_full.lean", text));
    let st = status(&server);
    let n = |k: &str| num(&st, &["memory", k]);
    assert_eq!((n("sheds"), n("early_stops"), n("retries"), n("check_limit_cancels")), (0, 0, 0, 0), "{st}");
    assert_eq!(s.left.load(SeqCst), 0);
    stop(server);
}
