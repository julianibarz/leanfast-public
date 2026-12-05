mod common;
use common::*;
use lf_core::proto::{self, CheckMsg, Request, Response};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
#[ignore]
fn heartbeat_and_status_latency_under_load() {
    let secs: u64 = std::env::var("PROBE_S").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let mut s = Scratch::new();
    s.cfg.heartbeat_ms = 1000;
    s.cfg.concurrency = 8;
    let server = Arc::new(s.start(Arc::new(FakeEngine::default())));
    let mut hs = Vec::new();
    for i in 0..8 {
        let f = format!("p{i}.lean");
        let text = format!("sleep {}\n-- {i}\n", secs * 1000);
        s.file(&f, &text);
        let msg = CheckMsg { argv: vec![f], cwd: s.work().to_str().unwrap().into(), env: vec![], main_module: None, contents: text.into_bytes() };
        let sock = s.cfg.socket.clone();
        hs.push(thread::spawn(move || {
            let mut c = UnixStream::connect(&sock).unwrap();
            c.write_all(&Request::Check(msg).encode()).unwrap();
            let (mut last, mut max, mut n) = (Instant::now(), Duration::ZERO, 0);
            loop {
                let payload = proto::read_frame(&mut c, proto::RESPONSE_MAGIC).unwrap();
                let gap = last.elapsed();
                last = Instant::now();
                if n > 0 { max = max.max(gap); }
                n += 1;
                if !matches!(Response::decode(&payload).unwrap(), Response::Heartbeat) { break; }
            }
            (max, n)
        }));
    }
    let srv = server.clone();
    let st = thread::spawn(move || {
        let (mut max, t0) = (Duration::ZERO, Instant::now());
        let mut n = 0;
        while t0.elapsed() < Duration::from_secs(secs) {
            let t = Instant::now();
            let _ = srv.status();
            max = max.max(t.elapsed());
            n += 1;
            thread::sleep(Duration::from_millis(100));
        }
        (max, n)
    });
    let (smax, sn) = st.join().unwrap();
    let gaps: Vec<(Duration, u32)> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    let gmax = gaps.iter().map(|g| g.0).max().unwrap();
    println!("PROBE heartbeat gap max {:.0} ms (target 1000) over {} clients; status latency max {:.0} ms over {sn} calls", gmax.as_secs_f64() * 1e3, gaps.len(), smax.as_secs_f64() * 1e3);
}
