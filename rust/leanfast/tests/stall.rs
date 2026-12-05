//! A stalled check files a bug bundle with its stack dump. A test binary of its own: the stall detector
//! needs the rest of the process idle, which the parallel tests of e2e.rs are not.

mod common;

use common::*;
use lf_core::json::Json;
use std::fs;
use std::sync::Arc;

#[test]
fn a_stalled_check_answers_70_and_its_bundle_holds_the_stack_dump() {
    let mut s = Scratch::new();
    let bugs = s.dir.join("bugs");
    s.cfg.stall_s = 1.0;
    s.cfg.bug_dir = Some(bugs.clone());
    let server = s.start(Arc::new(FakeEngine::default()));
    let f = s.file("stall.lean", "futexwait 20000\n");
    let out = s.run(&[&f]);
    assert_eq!((out.code, out.stdout.as_str()), (Some(70), ""), "{out:?}");
    assert!(out.stderr.starts_with("leanfast: internal error: the check stalled"), "{out:?}");
    let dump = out.stderr.split("stacks in ").nth(1).and_then(|t| t.split(')').next()).unwrap_or_else(|| panic!("{out:?}"));
    assert!(out.stderr.contains("leanfast: bug filed: "), "{out:?}");
    let ids: Vec<_> = fs::read_dir(&bugs).unwrap().flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).collect();
    assert_eq!(ids.len(), 1);
    let b = ids[0].path();
    let j = Json::parse(&fs::read_to_string(b.join("bug.json")).unwrap()).unwrap();
    assert_eq!((j.get("kind").and_then(Json::as_str), j.get("exit_code").and_then(Json::as_i64)), (Some("stall"), Some(70)));
    assert_eq!(j.get("attached").and_then(Json::as_str), Some(dump));
    let name = std::path::Path::new(dump).file_name().unwrap();
    let copied = b.join("attached").join(name);
    assert!(copied.join("stacks.json").is_file(), "{:?}", fs::read_dir(&copied).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>()));
    assert_eq!(fs::read(copied.join("stacks.json")).unwrap(), fs::read(std::path::Path::new(dump).join("stacks.json")).unwrap());
    assert_eq!(fs::read_to_string(b.join("stall.lean")).unwrap(), "futexwait 20000\n");
    stop(server);

    // With a previous release beside it, the stalled file goes there once, as a suspect.
    let mut p = Scratch::new();
    p.cfg.stall_s = 1.0;
    let prev = Scratch::new();
    let cfg = p.dir.join("client.json");
    fs::write(&cfg, format!(
        "{{\"socket\": \"{}\", \"transport\": \"socket\", \"failover_sockets\": [\"{}\"], \"failover_wait_s\": 30}}",
        p.cfg.socket.display(), prev.cfg.socket.display()
    )).unwrap();
    let primary = p.start(Arc::new(FakeEngine::default()));
    let standby = prev.start(Arc::new(Isolated));
    let f = p.file("stall.lean", "futexwait 20000\n");
    let out = Ran::from(p.client().env("LEANFAST_CONFIG", &cfg).arg(&f).output().unwrap());
    assert_eq!((out.stdout.as_str(), out.code), ("isolated: stall.lean\n", Some(0)), "{out:?}");
    let want = format!("leanfast: answered by {} as a suspect after {}: internal error: the check stalled", prev.cfg.socket.display(), p.cfg.socket.display());
    assert!(out.stderr.starts_with(&want), "{out:?}");
    stop(primary);
    stop(standby);
}

/// The previous release: it says whether it ran the check isolated.
struct Isolated;

impl lf_core::Engine for Isolated {
    fn check(&self, req: &lf_core::CheckRequest, _: &lf_core::CancelToken) -> lf_core::CheckResponse {
        lf_core::CheckResponse::verdict(format!("not isolated: {}\n", req.file_name).into_bytes(), 0)
    }

    fn check_isolated(&self, req: &lf_core::CheckRequest, _: &lf_core::CancelToken) -> lf_core::CheckResponse {
        lf_core::CheckResponse::verdict(format!("isolated: {}\n", req.file_name).into_bytes(), 0)
    }
}
