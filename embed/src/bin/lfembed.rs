//! Command line for the embedded engine: reference checks, and a line-driven `serve` mode that
//! the experiment scripts in exp/ use to run checks concurrently, cancel and kill them.
use lf_lean::{CancelToken, CheckRequest, EmbeddedEngine, Engine, KillMode, KillPolicy, RuntimeConfig};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("check") if args.len() >= 3 => check(&args[1..]),
        Some("serve") if args.len() >= 2 => serve(&args[1..]),
        _ => {
            eprintln!("usage: [LFEMBED_ISOLATED=1] lfembed check STORE|- FILE...\n       lfembed serve STORE|- [--no-thread-cwd]");
            2
        }
    };
    std::process::exit(code);
}

/// What a client started in `cwd` (default: ours) with our environment, and `LEAN_PATH` set to
/// `lean_path` if given, would send for `lean FILE`.
fn request(engine: &EmbeddedEngine, id: u64, file: &str, cwd: &str, lean_path: Option<&str>) -> Result<CheckRequest, String> {
    let own = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = if cwd.is_empty() { own } else { Path::new(cwd).to_path_buf() };
    let contents = std::fs::read(cwd.join(file)).map_err(|e| format!("{file}: {e}"))?;
    let mut env: Vec<(String, String)> =
        std::env::vars().filter(|(k, _)| k.starts_with("LEAN_") && (k != "LEAN_PATH" || lean_path.is_none())).collect();
    if let Some(p) = lean_path {
        env.push(("LEAN_PATH".into(), p.into()));
    }
    env.sort();
    Ok(CheckRequest {
        id,
        file_name: file.to_string(),
        contents,
        main_module: engine.main_module_for(Path::new(file), &cwd),
        cwd: cwd.to_string_lossy().into_owned(),
        env,
        options: Vec::new(),
    })
}

/// The process's original stdout: fd 1 itself is a sink once the runtime has started.
static OUT: OnceLock<Mutex<File>> = OnceLock::new();

fn new_engine(store: &str) -> (EmbeddedEngine, File) {
    let rt = lf_lean::runtime::start(RuntimeConfig::default()).expect("runtime");
    eprintln!("lfembed: task workers {}, thread stack {} MiB", rt.config.task_workers, rt.config.thread_stack >> 20);
    let fd = |f: Option<i32>| unsafe { File::from_raw_fd(f.expect("standard streams")) };
    let _ = OUT.set(Mutex::new(fd(rt.host_stdout)));
    (EmbeddedEngine::new((store != "-").then(|| Path::new(store))).expect("engine"), fd(rt.host_stdin))
}

/// Same contract as `lfengine check`: output on stdout, stats on stderr, the engine's exit code.
fn check(args: &[String]) -> i32 {
    let (engine, _) = new_engine(&args[0]);
    let mut code = 0;
    // LFEMBED_ISOLATED=1: every check through `check_isolated`
    let isolated = std::env::var("LFEMBED_ISOLATED").is_ok_and(|v| v == "1");
    for (i, file) in args[1..].iter().enumerate() {
        let req = request(&engine, i as u64, file, "", None).expect("read");
        let r = if isolated { engine.check_isolated(&req, &CancelToken::new()) } else { engine.check(&req, &CancelToken::new()) };
        OUT.get().unwrap().lock().unwrap().write_all(&r.stdout).unwrap();
        eprintln!("{}", r.stats_json);
        if r.fallback {
            code = 3;
        } else if r.exit_code != 0 {
            code = r.exit_code;
        }
    }
    code
}

fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn ms(d: Option<Duration>) -> String {
    d.map(|d| format!("{:.3}", d.as_secs_f64() * 1e3)).unwrap_or_else(|| "null".into())
}

/// Replies start with 0x1e "LF " so that anything a checked file writes straight to the
/// process's stdout can be told apart.
fn reply(json: String) {
    let mut out = OUT.get().unwrap().lock().unwrap();
    let _ = out.write_all(format!("\x1eLF {json}\n").as_bytes());
}

fn proc_status() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("0")
            .to_string()
    };
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let cpu = |t: libc::timeval| t.tv_sec as f64 * 1e3 + t.tv_usec as f64 / 1e3;
    format!(
        "{{\"rss_kb\":{},\"hwm_kb\":{},\"anon_kb\":{},\"file_kb\":{},\"threads\":{},\"utime_ms\":{:.0},\"stime_ms\":{:.0}",
        field("VmRSS:"),
        field("VmHWM:"),
        field("RssAnon:"),
        field("RssFile:"),
        field("Threads:"),
        cpu(ru.ru_utime),
        cpu(ru.ru_stime)
    )
}

/// Commands, one per line:
///   check ID FILE [CWD|- [LEAN_PATH]]   start a check as a client in CWD would send it;
///                           replies {"id":..} when it ends
///   cancel ID | kill ID     cooperative cancel | Engine::kill
///   policy MODE GRACE_MS|- [blind]   for the checks started after it (none park escape exit
///                           cancel); `blind` stops at the first instruction, without the checks
///   stat                    process figures, with the engine's own under "engine"
///   mem ID                  Engine::check_memory
///   release                 Engine::release_memory
///   healthy MS              do the task manager and the engine's cells answer within MS?
///   wait                    replies {"idle":true} once no check is running
///   held                    tests (LEANFAST_TEST_STOP_HOLD): {"held":ROUND} (0: no thread held stopped)
///   release ROUND           tests: lets the thread held in ROUND run on
///   refusals                refused stop signals by reason (engine::stop_refusals_by_reason)
///   pcs                     tests: where the careful stop's signals landed, [pc, reason], and lean_text's bounds
///   quit
fn serve(args: &[String]) -> i32 {
    let (engine, input) = new_engine(&args[0]);
    let engine = Arc::new(engine);
    if args.iter().any(|a| a == "--no-thread-cwd") {
        engine.set_thread_cwd(false);
    }
    let tokens: Arc<Mutex<HashMap<u64, CancelToken>>> = Arc::new(Mutex::new(HashMap::new()));
    let running = Arc::new(AtomicUsize::new(0));
    let mut policy = KillPolicy::default();
    reply("{\"ready\":true}".into());
    for line in BufReader::new(input).lines() {
        let line = line.unwrap_or_default();
        let w: Vec<&str> = line.split_whitespace().collect();
        match w.as_slice() {
            ["check", id, file, rest @ ..] => {
                let id: u64 = id.parse().unwrap_or(0);
                let file = file.to_string();
                let cwd = rest.first().filter(|c| **c != "-").unwrap_or(&"").to_string();
                let lean_path = rest.get(1).map(|p| p.to_string());
                let token = CancelToken::new();
                tokens.lock().unwrap().insert(id, token.clone());
                let (engine, tokens, running) = (engine.clone(), tokens.clone(), running.clone());
                running.fetch_add(1, SeqCst);
                std::thread::spawn(move || {
                    let t0 = Instant::now();
                    match request(&engine, id, &file, &cwd, lean_path.as_deref()) {
                        Ok(req) => {
                            let o = engine.check_with(&req, &token, policy);
                            let r = &o.response;
                            reply(format!(
                                "{{\"id\":{id},\"code\":{},\"fallback\":{},\"killed\":{},\"abandoned\":{},\"attempts\":{},\"refusals\":{},\"resumes\":{},\"ms\":{:.3},\"cancel_ms\":{},\"kill_ms\":{},\"out\":{},\"stats\":{}}}",
                                r.exit_code,
                                r.fallback,
                                o.killed,
                                o.abandoned,
                                o.stop_attempts,
                                o.stop_refusals,
                                o.stop_resumes,
                                t0.elapsed().as_secs_f64() * 1e3,
                                ms(o.cancel_latency),
                                ms(o.kill_latency),
                                quote(&String::from_utf8_lossy(&r.stdout)),
                                if r.stats_json.is_empty() { "null" } else { &r.stats_json }
                            ));
                        }
                        Err(e) => reply(format!("{{\"id\":{id},\"error\":{}}}", quote(&e))),
                    }
                    tokens.lock().unwrap().remove(&id);
                    running.fetch_sub(1, SeqCst);
                });
            }
            ["cancel", id] => {
                let id: u64 = id.parse().unwrap_or(0);
                let token = tokens.lock().unwrap().get(&id).cloned();
                if let Some(t) = token {
                    let t0 = Instant::now();
                    t.cancel();
                    reply(format!("{{\"cancelled\":{id},\"call_us\":{:.1}}}", t0.elapsed().as_secs_f64() * 1e6));
                }
            }
            ["kill", id] => engine.kill(id.parse().unwrap_or(0)),
            ["policy", mode, grace, rest @ ..] => {
                policy.careful = rest.first() != Some(&"blind");
                policy.mode = match *mode {
                    "none" => KillMode::None,
                    "park" => KillMode::Park,
                    "escape" => KillMode::Escape,
                    "exit" => KillMode::Exit,
                    "cancel" => KillMode::Cancel,
                    _ => policy.mode,
                };
                policy.grace = grace.parse::<u64>().ok().map(Duration::from_millis);
            }
            ["stat"] => reply(format!(
                "{},\"killed\":{},\"abandoned\":{},\"import_lock_ms\":{},\"leaked\":{},\"engine\":{}}}",
                proc_status(),
                engine.killed_threads(),
                engine.abandoned_threads(),
                ms(lf_lean::engine::import_lock_held()),
                unsafe { lf_lean::sys::lf_host_stdout_leaked() },
                engine.status_json().unwrap_or_else(|| "null".into())
            )),
            ["mem", id] => {
                let id: u64 = id.parse().unwrap_or(0);
                let bytes = engine.check_memory(id).map(|b| b.to_string()).unwrap_or_else(|| "null".into());
                reply(format!("{{\"mem\":{id},\"bytes\":{bytes}}}"));
            }
            ["held"] => reply(format!("{{\"held\":{}}}", lf_lean::engine::test_stop_held())),
            ["release", round] => lf_lean::engine::test_stop_release(round.parse().unwrap_or(0)),
            ["pcs"] => {
                let v: Vec<String> = lf_lean::engine::stop_signal_pcs().iter().map(|(pc, w)| format!("[{pc},{w}]")).collect();
                let (mut a, mut z) = (0usize, 0usize);
                unsafe { lf_lean::sys::lf_shim_lean_text(&mut a, &mut z) };
                reply(format!("{{\"pcs\":[{}],\"lean_text\":[{a},{z}]}}", v.join(",")));
            }
            ["refusals"] => {
                let r = lf_lean::engine::stop_refusals_by_reason();
                reply(format!("{{\"refusals\":{r:?}}}"));
            }
            ["release"] => {
                engine.release_memory();
                reply("{\"release\":true}".into());
            }
            ["healthy", ms] => {
                let ok = engine.healthy(Duration::from_millis(ms.parse().unwrap_or(1000)));
                reply(format!("{{\"healthy\":{ok}}}"));
            }
            ["wait"] => {
                while running.load(SeqCst) != 0 {
                    std::thread::sleep(Duration::from_millis(2));
                }
                reply("{\"idle\":true}".into());
            }
            ["quit"] => break,
            _ => {}
        }
    }
    0
}
