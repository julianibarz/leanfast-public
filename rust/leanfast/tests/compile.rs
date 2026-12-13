//! Module compiles (`lean FILE -o … -i … -c … --setup … --json`, what `lake build` runs): the client sends
//! the compile with the request and puts the files of the answer where the command line says.

mod common;

use common::*;
use lf_core::proto::{compile, COMPILE_ARG};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

/// Answers a compile with an envelope: its output names the compile it was asked for, and a file per
/// section the spec asks for; an error (exit 1, no files) for a file that says `error`.
#[derive(Default)]
struct Compiler {
    calls: AtomicUsize,
    seen: Mutex<Vec<(Vec<String>, Option<String>)>>,
}

fn envelope(sections: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = compile::MAGIC.to_vec();
    for (n, d) in sections {
        b.extend((n.len() as u16).to_le_bytes());
        b.extend(n.as_bytes());
        b.extend((d.len() as u64).to_le_bytes());
        b.extend(*d);
    }
    b
}

impl lf_core::Engine for Compiler {
    fn check(&self, req: &lf_core::CheckRequest, _: &lf_core::CancelToken) -> lf_core::CheckResponse {
        self.calls.fetch_add(1, SeqCst);
        self.seen.lock().unwrap().push((req.options.clone(), req.main_module.clone()));
        let spec = req.options.iter().find_map(|o| o.strip_prefix("leanfast.compile=")).unwrap_or("");
        if String::from_utf8_lossy(&req.contents).contains("error") {
            return lf_core::CheckResponse::verdict(envelope(&[("stdout", b"{\"severity\":\"error\"}\n")]), 1);
        }
        let out = format!("{{\"spec\":{}}}\n", spec.len());
        lf_core::CheckResponse::verdict(
            envelope(&[("stdout", out.as_bytes()), (".olean", b"OLEAN"), (".olean.server", b"SERVER"), (".ir", b"IR"), (".ilean", b"ILEAN"), (".c", b"C")]),
            0,
        )
    }

    fn check_isolated(&self, req: &lf_core::CheckRequest, cancel: &lf_core::CancelToken) -> lf_core::CheckResponse {
        self.check(req, cancel)
    }
}

#[test]
fn a_module_compile_writes_the_files_of_the_answer_and_is_never_cached() {
    let s = Scratch::new();
    let engine = Arc::new(Compiler::default());
    let server = s.start(engine.clone());
    let f = s.file("Pkg/M.lean", "def x := 1\n");
    s.file("build/Pkg/A.olean", "a");
    let w = s.work();
    let setup = w.join("M.setup.json");
    fs::write(&setup, format!(
        "{{\"plugins\":[],\"package\":\"pkg\",\"options\":{{\"autoImplicit\":false,\"maxHeartbeats\":400000}},\"name\":\"Pkg.«M-1»\",\"isModule\":false,\
         \"importArts\":{{\"Pkg.A\":[[\"{}\"]]}},\"dynlibs\":[]}}",
        w.join("build/Pkg/A.olean").display()
    )).unwrap();
    let o = w.join("out/M.olean");
    fs::create_dir_all(o.parent().unwrap()).unwrap();
    let (os, is, cs, ss) = (o.display().to_string(), w.join("out/M.ilean").display().to_string(), w.join("out/M.c").display().to_string(), setup.display().to_string());
    let args = [f.as_str(), "-o", &os, "-i", &is, "-c", &cs, "--setup", &ss, "--json"];
    let lp = w.join("build").display().to_string();
    for round in 1..=2 {
        let out = Ran::from(s.client().env("LEAN_PATH", &lp).args(args).output().unwrap());
        assert_eq!((out.stderr.as_str(), out.code), ("", Some(0)), "{out:?}");
        assert!(out.stdout.starts_with("{\"spec\":"), "{out:?}");
        assert_eq!(engine.calls.load(SeqCst), round, "a compile is never answered from the cache");
    }
    for (p, want) in [("out/M.olean", "OLEAN"), ("out/M.olean.server", "SERVER"), ("out/M.ir", "IR"), ("out/M.ilean", "ILEAN"), ("out/M.c", "C")] {
        assert_eq!(fs::read_to_string(w.join(p)).unwrap(), want, "{p}");
    }
    let (opts, main) = engine.seen.lock().unwrap()[0].clone();
    assert_eq!(opts.len(), 1);
    assert!(opts[0].starts_with(&COMPILE_ARG[2..]) && opts[0].contains("\"name\":\"Pkg.«M-1»\"") && opts[0].contains("\"o\":true"), "{opts:?}");
    assert_eq!(main.as_deref(), Some(lf_core::engine::join_module_name(&["Pkg", "M-1"]).unwrap().as_str()));

    // an error: the output, exit 1, and the files of the last good compile stay as they were
    fs::write(w.join(&f), "error\n").unwrap();
    let out = Ran::from(s.client().env("LEAN_PATH", &lp).args(args).output().unwrap());
    assert_eq!((out.stdout.as_str(), out.code), ("{\"severity\":\"error\"}\n", Some(1)), "{out:?}");
    assert_eq!(fs::read_to_string(&o).unwrap(), "OLEAN");

    // what the engine could not build as `lean` would is not served
    fs::write(&setup, "{\"plugins\":[\"x.so\"],\"name\":\"M\",\"isModule\":false,\"importArts\":{},\"dynlibs\":[]}").unwrap();
    let out = Ran::from(s.client().env("LEAN_PATH", &lp).args(args).output().unwrap());
    assert_eq!(out.code, Some(64), "{out:?}");
    fs::write(&setup, "{\"plugins\":[],\"name\":\"M\",\"isModule\":false,\"importArts\":{\"Pkg.A\":[[\"/elsewhere/A.olean\"]]},\"dynlibs\":[]}").unwrap();
    let out = Ran::from(s.client().env("LEAN_PATH", &lp).args(args).output().unwrap());
    assert_eq!(out.code, Some(64), "{out:?}");
    assert!(out.stderr.contains("the .olean of Pkg.A is not the one LEAN_PATH finds"), "{out:?}");
    stop(server);
}
