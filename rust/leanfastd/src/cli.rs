//! The `leanfastd` command line: the server, its control commands and the audit. Shared by the plain
//! binary (engines "stock" and "pipe") and by host programs that add an engine of their own.

use crate::engines::{PipeEngine, StockEngine};
use lf_core::config::Config;
use lf_core::proto::Request;
use lf_core::Engine;
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;

const USAGE: &str = "usage:
  leanfastd serve --config FILE          run the server
  leanfastd status   [--config FILE | --socket PATH] [--reset]
                                         in-flight checks, cache, memory and answer figures (JSON);
                                         --reset: the since_reset figures start anew after this answer
  leanfastd cancel ID [...]              cancel one check
  leanfastd shed     [...]               cancel the newest check
  leanfastd quarantine [...] [--clear]   the files answered \"killed\" at once because they were
                                         stopped for memory or time (JSON); --clear: forget them.
                                         Without a server it reads or removes the file in the store
  leanfastd shutdown [...]               stop the server
  leanfastd ping     [...]
  leanfastd profile  [...] --out DIR     write the samples of the profiler (server started with
                                         LEANFAST_PROF=HZ[,RECORDS[,cpu|wall]]) since the last dump to DIR, with
                                         /proc/self/maps and the threads seen; starts a new window
  leanfastd bugs [--config FILE | --bug-dir DIR]
                                         the bug bundles filed for answers without a verdict (JSON)
  leanfastd version                      release and commit of this binary
  leanfastd stacks   [...] --out DIR     write the stack of every thread of the server to DIR
                                         (stacks.json, maps.txt; linux/lfprof.py DIR prints them),
                                         with the check each thread works for; needs no profiler
  leanfastd mark-restart [...]           leave the sign that a server will be back shortly, so that
                                         clients wait for it (for a supervisor, before it restarts)
  leanfastd audit --config FILE [--limit N]   re-check marked rejections with stock Lean";

fn fail(msg: &str) -> ! {
    eprintln!("leanfastd: {msg}");
    exit(2)
}

struct Args {
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
    limit: Option<usize>,
    reset: bool,
    clear: bool,
    out: Option<PathBuf>,
    bug_dir: Option<PathBuf>,
    rest: Vec<String>,
}

fn parse(args: &[String]) -> Args {
    let mut a = Args { config: None, socket: None, limit: None, reset: false, clear: false, out: None, bug_dir: None, rest: Vec::new() };
    let mut it = args.iter();
    while let Some(x) = it.next() {
        let mut value = |name: &str| it.next().cloned().unwrap_or_else(|| fail(&format!("{name} needs a value")));
        match x.as_str() {
            "--config" => a.config = Some(value("--config").into()),
            "--socket" => a.socket = Some(value("--socket").into()),
            "--limit" => a.limit = Some(value("--limit").parse().unwrap_or_else(|_| fail("--limit needs a number"))),
            "--reset" => a.reset = true,
            "--clear" => a.clear = true,
            "--out" => a.out = Some(value("--out").into()),
            "--bug-dir" => a.bug_dir = Some(value("--bug-dir").into()),
            _ => a.rest.push(x.clone()),
        }
    }
    a
}

fn config(a: &Args) -> Config {
    let path = a
        .config
        .clone()
        .or_else(|| std::env::var_os("LEANFAST_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| fail("--config FILE (or LEANFAST_CONFIG) is required"));
    Config::load(&path).unwrap_or_else(|e| fail(&e))
}

fn socket(a: &Args) -> PathBuf {
    match &a.socket {
        Some(s) => s.clone(),
        None => config(a).socket,
    }
}

/// `leanfastd quarantine`: through the server if one answers, else on the file in the store.
fn quarantine(a: &Args) {
    use crate::quarantine::{file, Table};
    use lf_core::json::Json;
    use lf_core::proto::Response;
    use std::io::ErrorKind;
    let ask = if a.clear { Request::QuarantineClear } else { Request::Status };
    match crate::control::request(&socket(a), &ask) {
        Ok(Response::Text(t)) if a.clear => println!("{t}"),
        Ok(Response::Text(t)) => match Json::parse(&t).ok().and_then(|j| j.get("quarantine").cloned()) {
            Some(q) => println!("{q}"),
            None => fail("this server has no quarantine"),
        },
        Ok(other) => fail(&format!("the server answered {other:?}")),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) && a.socket.is_none() => {
            let cfg = config(a);
            let path = file(&lf_core::cache::StoreLayout::new(&cfg.store));
            let now = lf_core::platform::now_ms();
            let files = Table::load(&path, cfg.quarantine_hours, now).to_json(now, true).get("files").cloned();
            if !a.clear {
                println!("{}", Json::obj().with("server", false).with("hours", cfg.quarantine_hours).with("files", files));
                return;
            }
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => fail(&format!("cannot remove {}: {e}", path.display())),
                _ => println!("{}", Json::obj().with("server", false).with("cleared", files.and_then(|f| f.as_arr().map(|f| f.len())))),
            }
        }
        Err(e) => {
            eprintln!("leanfastd: {e}");
            exit(1)
        }
    }
}

/// A host's own engines: `None` when `cfg.engine` is not one of them.
pub type EngineFactory<'a> = &'a dyn Fn(&Config) -> Option<Result<Arc<dyn Engine>, String>>;

fn engine(cfg: &Config, extra: EngineFactory) -> Arc<dyn Engine> {
    match extra(cfg) {
        Some(Ok(e)) => return e,
        Some(Err(e)) => fail(&format!("engine \"{}\": {e}", cfg.engine)),
        None => {}
    }
    match cfg.engine.as_str() {
        "stock" => Arc::new(StockEngine::new(&cfg.stock_lean).threads_per_check(cfg.threads_per_check())),
        "pipe" => {
            // `lfengine` finds the toolchain's library through LEANFAST_SYSROOT: bin/lean -> toolchain root.
            let sysroot = cfg.pipe_sysroot.clone().or_else(|| {
                let lean = std::fs::canonicalize(&cfg.stock_lean).ok()?;
                Some(lean.parent()?.parent()?.to_str()?.to_string())
            });
            let scratch = cfg.store.join("pipe-scratch");
            match PipeEngine::new(cfg.pipe_command.clone(), sysroot, scratch, cfg.concurrency) {
                Ok(e) => Arc::new(e.threads_per_check(cfg.threads_per_check())),
                Err(e) => fail(&format!("pipe engine: {e}")),
            }
        }
        other => fail(&format!("unknown engine \"{other}\" (built in: \"stock\" and \"pipe\")")),
    }
}

/// Runs the command line of this process and exits. `extra` is asked first for the configured engine;
/// it is called only for `serve`, after the configuration was read.
pub fn run(extra: EngineFactory) -> ! {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = argv.first() else { fail(USAGE) };
    let a = parse(&argv[1..]);
    let control = |req: Request| match crate::control::text(&socket(&a), &req) {
        Ok(t) => println!("{t}"),
        Err(e) => {
            eprintln!("leanfastd: {e}");
            exit(1)
        }
    };
    match cmd.as_str() {
        "serve" => {
            let cfg = config(&a);
            let engine = engine(&cfg, extra);
            // After the engine: a host's engine may set environment variables before other threads exist.
            if let Some(line) = crate::prof::start_from_env() {
                lf_core::platform::write_stderr(&format!("{line}\n"));
            }
            if let Err(e) = crate::serve_until_signal(cfg, engine) {
                eprintln!("leanfastd: {e}");
                exit(1);
            }
            // Check threads that ignored their cancellation must not keep the process alive, nor may
            // an exit handler wait for what they hold. The server has written out everything.
            lf_core::platform::exit_now(0);
        }
        "status" => control(if a.reset { Request::StatusReset } else { Request::Status }),
        "shed" => control(Request::Shed),
        "quarantine" => quarantine(&a),
        "shutdown" => control(Request::Shutdown),
        "ping" => control(Request::Ping),
        "version" => println!("leanfastd {} (commit {})", lf_core::bugs::VERSION, lf_core::bugs::COMMIT),
        "bugs" => {
            let dir = a.bug_dir.clone().or_else(|| config(&a).bug_dir).unwrap_or_else(|| fail("no bug_dir in the configuration"));
            match lf_core::bugs::list(&dir) {
                Ok(j) => println!("{j}"),
                Err(e) => fail(&e),
            }
        }
        "profile" => {
            let out = a.out.clone().unwrap_or_else(|| fail("profile needs --out DIR"));
            let out = std::env::current_dir().map(|d| d.join(&out)).unwrap_or(out);
            control(Request::Profile(out.to_string_lossy().into_owned()))
        }
        "stacks" => {
            let out = a.out.clone().unwrap_or_else(|| fail("stacks needs --out DIR"));
            let out = std::env::current_dir().map(|d| d.join(&out)).unwrap_or(out);
            control(Request::Stacks(out.to_string_lossy().into_owned()))
        }
        "mark-restart" => {
            let (socket, spool) = match &a.socket {
                Some(s) => (s.clone(), None),
                None => {
                    let cfg = config(&a);
                    (cfg.socket, cfg.spool)
                }
            };
            lf_core::restart::mark(Some(&socket), spool.as_deref());
        }
        "cancel" => {
            let id = a.rest.first().and_then(|s| s.parse().ok()).unwrap_or_else(|| fail("cancel needs a check id"));
            control(Request::Cancel(id))
        }
        "audit" => {
            let cfg = config(&a);
            match crate::audit::run_audit(&cfg, a.limit, &mut std::io::stdout()) {
                Ok(s) => {
                    println!(
                        "audited {}: {} agree, {} disagree, {} inconclusive",
                        s.audited, s.agreed, s.disagreed, s.inconclusive
                    );
                    exit(if s.disagreed > 0 { 3 } else { 0 });
                }
                Err(e) => {
                    eprintln!("leanfastd: audit: {e}");
                    exit(1);
                }
            }
        }
        "-h" | "--help" | "help" => println!("{USAGE}"),
        _ => fail(USAGE),
    }
    exit(0)
}
