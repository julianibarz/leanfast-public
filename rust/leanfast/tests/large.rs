//! Outputs larger than one answer frame (`proto::MAX_FRAME`, 1 GiB): they come in parts
//! (`Response::Chunk`) to a client that asks (`proto::CHUNKS_ENV`), which writes them to stdout as they
//! arrive, byte for byte, with the verdict's exit code; a client that does not ask gets an internal
//! error that says why instead of a frame it would refuse. The tests lower the frame limit
//! (`ServerOptions::frame_limit`) to try this with kilobytes; one ignored test does it with more than
//! 1 GiB.

mod common;

use common::*;
use leanfastd::ServerOptions;
use lf_core::proto::{self, CheckMsg, Request, Response};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Stdio;
use std::sync::Arc;
use std::thread;

const LIMIT: usize = 4096;

fn small_frames() -> ServerOptions {
    ServerOptions { frame_limit: LIMIT, ..ServerOptions::default() }
}

fn bytes_of(mut c: std::process::Command) -> (Vec<u8>, String, Option<i32>) {
    let o = c.stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
    (o.stdout, String::from_utf8_lossy(&o.stderr).into_owned(), o.status.code())
}

#[test]
fn an_output_larger_than_a_frame_arrives_whole_over_the_socket_and_the_spool() {
    let s = Scratch::new();
    let server = s.start_with(Arc::new(FakeEngine::default()), small_frames());
    let n = 100_003;
    let f = s.file("big.lean", &format!("big {n}\n"));
    let want = FakeEngine::big_output(n);
    let spool = s.cfg.spool.clone().unwrap();
    // engine, then the store (read back without a second copy), over each transport
    for transport in ["socket", "spool", "socket", "spool"] {
        let mut c = s.client();
        c.env("LEANFAST_TRANSPORT", transport).env("LEANFAST_SPOOL", &spool).arg(&f);
        let (out, err, code) = bytes_of(c);
        assert_eq!((err.as_str(), code), ("", Some(1)), "{transport}");
        assert!(out == want, "{transport}: {} bytes, want {}", out.len(), want.len());
    }
    assert_eq!(paths(&s.verdicts(&server))[0], "engine");
    server.flush();
    assert_eq!(fs::read_dir(spool.join("rep")).unwrap().count(), 0, "replies are collected");
    stop(server);
    // a new server answers from the store, written in pieces
    let server = s.start_with(Arc::new(FakeEngine::default()), small_frames());
    let mut c = s.client();
    c.arg(&f);
    let (out, _, code) = bytes_of(c);
    assert_eq!(code, Some(1));
    assert!(out == want);
    assert_eq!(paths(&s.verdicts(&server)).last().map(String::as_str), Some("cache"));
    stop(server);
}

fn check_msg(s: &Scratch, file: &str, contents: &str, chunks: bool) -> CheckMsg {
    let mut env = Vec::new();
    if chunks {
        env.push((proto::CHUNKS_ENV.to_string(), "1".to_string()));
    }
    CheckMsg {
        argv: vec![file.into()],
        cwd: s.work().to_str().unwrap().into(),
        env,
        main_module: None,
        contents: contents.as_bytes().to_vec(),
    }
}

/// Every frame of the answer, without heartbeats.
fn frames(s: &Scratch, msg: CheckMsg) -> Vec<Response> {
    let mut c = UnixStream::connect(&s.cfg.socket).unwrap();
    c.write_all(&Request::Check(msg).encode()).unwrap();
    let mut out = Vec::new();
    loop {
        let payload = proto::read_frame(&mut c, proto::RESPONSE_MAGIC).unwrap();
        assert!(payload.len() <= LIMIT, "a frame of {} bytes", payload.len());
        match Response::decode(&payload).unwrap() {
            Response::Heartbeat | Response::Running => {}
            r @ Response::Chunk(_) => out.push(r),
            r => {
                out.push(r);
                let mut more = [0u8; 1];
                assert_eq!(c.read(&mut more).unwrap(), 0, "nothing after the final frame");
                return out;
            }
        }
    }
}

#[test]
fn parts_go_only_to_a_client_that_asks_and_others_are_told_why() {
    let s = Scratch::new();
    let server = s.start_with(Arc::new(FakeEngine::default()), small_frames());
    let n = 10_000u64;
    let want = FakeEngine::big_output(n);
    let text = format!("big {n}\n");
    s.file("big.lean", &text);
    let got = frames(&s, check_msg(&s, "big.lean", &text, true));
    // parts of half the frame limit, then the verdict with the rest
    let chunk = LIMIT / 2;
    assert_eq!(got.len(), n as usize / chunk + 1);
    let mut all = Vec::new();
    for (i, r) in got.iter().enumerate() {
        match r {
            Response::Chunk(p) => {
                assert_eq!(p.len(), chunk);
                all.extend_from_slice(p);
            }
            Response::Verdict { exit_code: 1, stdout } if i + 1 == got.len() => all.extend_from_slice(stdout),
            r => panic!("frame {i}: {r:?}"),
        }
    }
    assert!(all == want);

    // A client that does not read parts (one from before them): an internal error that says why, never
    // a frame it would refuse. Same identity: from the store this time.
    let got = frames(&s, check_msg(&s, "big.lean", &text, false));
    match &got[..] {
        [Response::Killed { exit_code: 70, reason }] => {
            assert!(reason.starts_with("internal error: the output (10000 bytes) is larger than one answer frame (4096 bytes)"), "{reason}");
            assert!(reason.contains("use a newer leanfast client"), "{reason}");
        }
        r => panic!("{r:?}"),
    }
    // An output that fits: the one verdict frame, for either client, as before.
    let text = "big 1000\n";
    s.file("small.lean", text);
    for chunks in [false, true] {
        let got = frames(&s, check_msg(&s, "small.lean", text, chunks));
        assert_eq!(got, [Response::Verdict { exit_code: 1, stdout: FakeEngine::big_output(1000) }]);
    }
    let v = s.verdicts(&server);
    assert_eq!(paths(&v), ["engine", "cache", "engine", "cache"]);
    stop(server);
}

/// A listener that answers the request on each connection as `answers` says, in turn.
fn scripted(s: &Scratch, answers: Vec<Vec<u8>>) -> thread::JoinHandle<()> {
    let _ = fs::remove_file(&s.cfg.socket);
    let l = UnixListener::bind(&s.cfg.socket).unwrap();
    thread::spawn(move || {
        for a in answers {
            let (mut c, _) = l.accept().unwrap();
            proto::read_frame(&mut c, proto::REQUEST_MAGIC).unwrap();
            let _ = c.write_all(&a);
        }
    })
}

fn in_parts(code: i32, out: &[u8], chunk: usize) -> Vec<u8> {
    let mut w = Vec::new();
    proto::write_verdict(&mut w, code, out, true, chunk).unwrap();
    w
}

#[test]
fn an_answer_broken_off_in_its_parts_is_resumed_only_where_the_next_one_agrees() {
    let s = Scratch::new();
    let f = s.file("a.lean", "x\n");
    let out = FakeEngine::big_output(10_000);
    let run = |answers: Vec<Vec<u8>>| {
        let h = scripted(&s, answers);
        let mut c = s.patient_client(10_000);
        c.arg(&f);
        let r = bytes_of(c);
        h.join().unwrap();
        r
    };
    // the first connection breaks after two parts; the next answers whole, in other parts
    let first = in_parts(1, &out, 1500);
    let cut = 2 * (8 + 1 + 4 + 1500);
    let (got, err, code) = run(vec![first[..cut].to_vec(), in_parts(1, &out, 4000)]);
    assert_eq!((err.as_str(), code), ("", Some(1)));
    assert!(got == out, "{} bytes", got.len());
    // ... or in one frame, as a server without parts would
    let (got, err, code) = run(vec![first[..cut].to_vec(), proto::Response::encode_verdict(1, &out)]);
    assert_eq!((err.as_str(), code), ("", Some(1)));
    assert!(got == out);
    // broken off twice, the second time further on
    let (got, _, code) = run(vec![first[..cut].to_vec(), first[..3 * cut].to_vec(), in_parts(1, &out, 7)]);
    assert_eq!(code, Some(1));
    assert!(got == out);

    // The next answer's output differs from what was written: an internal error, nothing more written.
    let mut other = out.clone();
    other[10] ^= 1;
    let (got, err, code) = run(vec![first[..cut].to_vec(), in_parts(1, &other, 4000)]);
    assert_eq!(code, Some(70));
    assert_eq!(got, out[..3000]);
    assert!(err.contains("internal error: the output of the answer sent again differs from the 3000 bytes of it already written"), "{err}");
    assert!(err.contains("3000 bytes of the output of an answer that did not reach this client whole were written to stdout before"), "{err}");
    // ... or is shorter than it
    let (got, err, code) = run(vec![first[..cut].to_vec(), proto::Response::encode_verdict(1, &out[..2000])]);
    assert_eq!(code, Some(70));
    assert_eq!(got, out[..3000]);
    assert!(err.contains("internal error: the answer sent again has 2000 bytes of output, fewer than the 3000 already written"), "{err}");
    // ... or is no verdict at all
    let killed = proto::Response::Killed { exit_code: 137, reason: "killed: memory limit".into() }.encode();
    let (got, err, code) = run(vec![first[..cut].to_vec(), killed]);
    assert_eq!(code, Some(137));
    assert_eq!(got, out[..3000]);
    assert!(err.starts_with("leanfast: killed: memory limit\n"), "{err}");
}

#[test]
fn a_spool_reply_with_parts_must_be_whole() {
    let s = Scratch::new();
    let spool = s.cfg.spool.clone().unwrap();
    let f = s.file("a.lean", "x\n");
    let out = FakeEngine::big_output(5000);
    // A fake server on the spool: answers each request with the bytes given, as one reply file.
    for (reply, want) in [
        (in_parts(1, &out, 1000), Ok(())),
        (in_parts(1, &out, 1000)[..3000].to_vec(), Err("internal error: spool: the reply ends early")),
        ([in_parts(1, &out, 1000), b"x".to_vec()].concat(), Err("internal error: spool: bytes after the reply")),
    ] {
        fs::create_dir_all(spool.join("req")).unwrap();
        fs::create_dir_all(spool.join("rep")).unwrap();
        fs::write(spool.join("alive"), "1 1").unwrap();
        let sp = spool.clone();
        let h = thread::spawn(move || loop {
            let Some(e) = fs::read_dir(sp.join("req")).unwrap().flatten().find(|e| e.path().extension().is_some_and(|x| x == "req")) else {
                thread::sleep(std::time::Duration::from_millis(2));
                continue;
            };
            let name = e.path().file_stem().unwrap().to_str().unwrap().to_string();
            fs::remove_file(e.path()).unwrap();
            let tmp = sp.join("rep").join(format!("{name}.tmp"));
            fs::write(&tmp, &reply).unwrap();
            fs::rename(&tmp, sp.join("rep").join(format!("{name}.rep"))).unwrap();
            return;
        });
        let mut c = s.client();
        c.env("LEANFAST_TRANSPORT", "spool").env("LEANFAST_SPOOL", &spool).env("LEANFAST_STALL_MS", "0").arg(&f);
        let (got, err, code) = bytes_of(c);
        h.join().unwrap();
        match want {
            Ok(()) => {
                assert_eq!((err.as_str(), code), ("", Some(1)));
                assert!(got == out);
            }
            Err(why) => {
                assert_eq!(code, Some(70), "{err}");
                assert!(err.starts_with(&format!("leanfast: {why}")), "{err}");
            }
        }
    }
}

/// More than 1 GiB of output, through the real client to a file, then again (from the store's copy in
/// memory, over the spool, and from the store's file in a new server): the bytes and exit code are the
/// engine's, and the client never holds the output: it runs with 600 MiB of address space. Run by
/// hand: `cargo test -p leanfast --test large -- --ignored --nocapture`.
#[test]
#[ignore]
fn an_output_over_one_gib() {
    let mut s = Scratch::new();
    // gigabytes in the store, the spool and the output file: removed however the test ends (a
    // `Scratch` keeps its directory after a failure)
    struct Remove(std::path::PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _remove = Remove(s.dir.clone());
    s.cfg.store_cap_bytes = 8 << 30;
    let mut server = s.start(Arc::new(FakeEngine::default()));
    let n: u64 = (1 << 30) + (1 << 28) + 12_345;
    let f = s.file("huge.lean", &format!("big {n}\n"));
    let mut want = blake3::Hasher::new();
    big_output_into(0, n, |b| {
        want.update(b);
    });
    let want = want.finalize();
    for (round, transport) in ["socket", "socket", "spool", "socket"].iter().enumerate() {
        if round == 3 {
            stop(server);
            server = s.start(Arc::new(FakeEngine::default()));
        }
        let dest = s.dir.join("out");
        let t0 = std::time::Instant::now();
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "ulimit -v 614400 && exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_leanfast"), &f]);
        for (k, v) in s.client().get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        c.current_dir(s.work()).env("LEANFAST_TRANSPORT", transport).env("LEANFAST_SPOOL", s.cfg.spool.as_ref().unwrap());
        let status = c.stdout(fs::File::create(&dest).unwrap()).stderr(Stdio::piped()).spawn().unwrap().wait_with_output().unwrap();
        let took = t0.elapsed();
        assert_eq!(status.status.code(), Some(1), "{}", String::from_utf8_lossy(&status.stderr));
        assert_eq!(fs::metadata(&dest).unwrap().len(), n);
        let mut got = blake3::Hasher::new();
        let mut file = fs::File::open(&dest).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let k = file.read(&mut buf).unwrap();
            if k == 0 {
                break;
            }
            got.update(&buf[..k]);
        }
        assert_eq!(got.finalize(), want, "round {round}");
        let hwm = fs::read_to_string("/proc/self/status").unwrap().lines().find(|l| l.starts_with("VmHWM")).unwrap_or("").to_string();
        eprintln!("round {round} ({transport}): {n} bytes in {:.1} s; this process (server and engine) {hwm}", took.as_secs_f64());
        fs::remove_file(&dest).unwrap();
        server.flush();
    }
    assert_eq!(paths(&s.verdicts(&server)), ["engine", "cache", "cache", "cache"]);
    stop(server);
}
