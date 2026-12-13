//! leanfast: a drop-in for `lean FILE`.
//!
//! Sends the file to the leanfast server and prints the verdict it returns: the same stdout and exit
//! code as stock Lean. It never runs stock Lean, on any path. The output is written to stdout as it
//! arrives: a large one comes in parts (`proto::Response::Chunk`, `proto::CHUNKS_ENV`) and is never
//! held whole (`out`).
//!
//! While no answer comes (no server is there, it leaves for a fresh process and says so, the
//! connection breaks, nothing arrives for the stall time, the server asks for the request again) the
//! request is sent again, quietly, for up to `client_wait_s` (600 s by default); a server that sends
//! heartbeats for the request starts that wait anew (over the file transport: a server that was seen
//! alive while it had the request, or answered it "retry"). Then the client exits with 75 and one line,
//! `leanfast: no verdict: the server at SOCKET did not answer within N s`.
//!
//! An answer without a verdict prints its reason on stderr and exits with the server's code: a check
//! the server stopped (timeout, `cancel`, memory, machine capacity, quarantine: 124, 130, 137 by
//! default; for a file that crashed the server, SIGABRT, 134 in a shell; `leanfast: killed: REASON`),
//! or one it could not check (70, `leanfast: internal error:
//! REASON (check ID); this file could not be checked`). A request whose check was running each time the
//! server ended without an answer, `BROKEN_LIMIT` times (the server says when it runs:
//! `proto::Response::Running`; `QUEUED_LIMIT` ends while it was queued, `STRAY_LIMIT` before any
//! heartbeat), is run alone once more (`proto::SUSPECT_ENV`, in the solo lane, isolated); only when the
//! server ends while that run is going is it given up with 70 too, so that a file that brings the
//! server down is not sent to every server that follows. A server that left on purpose (a restart, for
//! memory say: `lf_core::restart::left_on_purpose_since`) is not counted: it answers its requests
//! "retry", and the one after it deals with what took it to its limits.
//!
//! Only `leanfast FILE` is served, with at most `-j N`, `-jN` or `--threads=N` anywhere (they do not
//! change Lean's answer; the server uses its own thread pool): other arguments exit with 64.
//!
//! With `failover_sockets`, a request whose server answered an internal error, or nothing within
//! `failover_wait_s`, goes to the next server in the list (never to stock Lean); a stopped check is
//! an answer and is not sent on. `client_wait_s` stays the wait in all. With `bug_dir`, an answer
//! without a verdict that the client gives itself (75, 70) and every failover file a bug bundle
//! (`lf_core::bugs`; one more line on stderr: `leanfast: bug filed: ID (DIR)`).
//!
//! Settings come from the environment, or from the configuration file named by `LEANFAST_CONFIG` (or
//! `leanfast.json` next to this binary when the environment names neither a socket nor a spool):
//!   LEANFAST_SOCKET      the server's Unix socket
//!   LEANFAST_SPOOL       spool directory of the file transport
//!   LEANFAST_TRANSPORT   auto (default: socket, then spool if the socket cannot be used) | socket | spool
//!   LEANFAST_STALL_MS    drop the connection and send again after this long without a frame (0: never)
//!   LEANFAST_WAIT_MS     how long to keep sending while no server answers
//!   LEANFAST_DEBUG       if set, say on stderr why a request is sent again
//!   LEANFAST_FAILOVER_WAIT_MS, LEANFAST_BUG_DIR   for failover_wait_s and bug_dir
//!   LEANFAST_NO_RETENTION  1: as the configuration's no_retention (socket only, bundles without the file)

use lf_core::config::Config;
use lf_core::json::Json;
use lf_core::engine::join_module_name;
use lf_core::platform;
use lf_core::restart;
use lf_core::proto::{self, CheckMsg, Request, Response};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant};

/// Exit codes of the answers the client gives itself (sysexits.h).
const EX_USAGE: i32 = 64;
const EX_SOFTWARE: i32 = 70;
const EX_TEMPFAIL: i32 = 75;

/// Connections that broke while the request's check ran (the server had said so), without an orderly
/// "retry", before the client runs it alone once more; connections that broke while it was queued
/// (the server had sent a heartbeat, never that it runs: another check, or none, took the server
/// down); and connections that broke after the request was written but before any frame, which a
/// server that leaves also causes now and then.
const BROKEN_LIMIT: u32 = 3;
const QUEUED_LIMIT: u32 = 20;
/// A restart sign this recent makes the client wait for the socket to come back rather than go to the
/// spool (`attempt`).
const RESTART_SIGN_MS: u64 = 60_000;
const STRAY_LIMIT: u32 = 10;

#[derive(Clone)]
struct Settings {
    socket: Option<PathBuf>,
    spool: Option<PathBuf>,
    transport: String,
    stall_ms: u64,
    wait_ms: u64,
    debug: bool,
    /// Why the configuration file was not used, if it was not.
    config_error: Option<String>,
    /// Further servers, in order, for a request the one before could not answer.
    failover: Vec<PathBuf>,
    failover_wait_ms: u64,
    bug_dir: Option<PathBuf>,
    bug_limits: lf_core::bugs::Limits,
    toolchain_id: String,
    deps_fingerprint: String,
}

fn var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

fn settings() -> Settings {
    let mut s = Settings {
        socket: var("LEANFAST_SOCKET").map(PathBuf::from),
        spool: var("LEANFAST_SPOOL").map(PathBuf::from),
        transport: var("LEANFAST_TRANSPORT").and_then(|v| v.into_string().ok()).unwrap_or_default(),
        stall_ms: u64::MAX,
        wait_ms: u64::MAX,
        debug: var("LEANFAST_DEBUG").is_some(),
        config_error: None,
        failover: Vec::new(),
        failover_wait_ms: 0,
        bug_dir: None,
        bug_limits: lf_core::bugs::Limits::of(&Config::default()),
        toolchain_id: String::new(),
        deps_fingerprint: String::new(),
    };
    let number = |name: &str| var(name).and_then(|v| v.to_str()?.parse::<u64>().ok());
    if let Some(ms) = number("LEANFAST_STALL_MS") {
        s.stall_ms = ms;
    }
    if let Some(ms) = number("LEANFAST_WAIT_MS") {
        s.wait_ms = ms;
    }
    let file = match var("LEANFAST_CONFIG") {
        Some(p) => Some(PathBuf::from(p)),
        None if s.socket.is_none() && s.spool.is_none() => machine_config(),
        None => None,
    };
    let cfg = file.and_then(|p| Config::load_lenient(&p).map_err(|e| s.config_error = Some(e)).ok());
    let defaults = Config::default();
    let cfg_ref = cfg.as_ref();
    if s.socket.is_none() {
        s.socket = cfg_ref.map(|c| c.socket.clone());
    }
    if s.spool.is_none() {
        s.spool = cfg_ref.and_then(|c| c.spool.clone());
    }
    if s.transport.is_empty() {
        s.transport = cfg_ref.map_or(defaults.transport.clone(), |c| c.transport.clone());
    }
    if s.stall_ms == u64::MAX {
        s.stall_ms = cfg_ref.map_or(defaults.client_stall_ms, |c| c.client_stall_ms);
    }
    if s.wait_ms == u64::MAX {
        s.wait_ms = cfg_ref.map_or(defaults.client_wait_ms, |c| c.client_wait_ms);
    }
    let c = cfg_ref.unwrap_or(&defaults);
    s.failover = c.failover_sockets.clone();
    s.failover_wait_ms = number("LEANFAST_FAILOVER_WAIT_MS").unwrap_or(c.failover_wait_ms);
    s.bug_dir = var("LEANFAST_BUG_DIR").map(PathBuf::from).or_else(|| c.bug_dir.clone());
    s.bug_limits = lf_core::bugs::Limits::of(c);
    // `no_retention` (the configuration's, or LEANFAST_NO_RETENTION=1 for a client without one): the
    // request never goes through the spool (a file), and a bundle holds the file's hash, not its bytes.
    if c.no_retention || var("LEANFAST_NO_RETENTION").is_some_and(|v| v != "0" && !v.is_empty()) {
        s.spool = None;
        s.transport = "socket".to_string();
        s.bug_limits.keep_contents = false;
    }
    s.toolchain_id = c.toolchain_id.clone();
    s.deps_fingerprint = c.deps_fingerprint.clone();
    s
}

/// `leanfast.json` next to this binary, else this release's file on this machine:
/// `$LEANFAST_LOCAL/VERSION/leanfast.json` (default `~/.config/leanfast/VERSION/leanfast.json`, written
/// by the release's install.sh), so that a release directory needs nothing of the machine it runs on.
fn machine_config() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok()?.with_file_name("leanfast.json");
    if beside.exists() {
        return Some(beside);
    }
    let local = var("LEANFAST_LOCAL").map(PathBuf::from).or_else(|| var("HOME").map(|h| Path::new(&h).join(".config/leanfast")))?;
    Some(local.join(lf_core::bugs::VERSION).join("leanfast.json"))
}

/// Ends without a verdict: the lines of `text` on stderr, each after `leanfast: `, then `code`.
fn no_verdict(code: i32, text: &str) -> ! {
    say(text);
    let written = out::written();
    if written > 0 {
        say(&format!("{written} bytes of the output of an answer that did not reach this client whole were written to stdout before"));
    }
    end(code);
}

/// The verdict's output on stdout, written as it arrives: an output in parts (`Response::Chunk`) is
/// never held whole. Should the connection break while the parts come, the request goes again, and
/// the next answer's output is written from where the last stopped, once its first bytes are found to
/// be the ones already written (a BLAKE3 sum of each); one that differs, or is shorter, is an internal
/// error.
mod out {
    use std::io::{self, Write};
    use std::sync::Mutex;

    struct Out {
        /// Bytes on stdout so far, and their sum.
        written: u64,
        sum: blake3::Hasher,
        /// Of the answer being read: its bytes so far, and the sum of those of them already written.
        pos: u64,
        again: blake3::Hasher,
        /// Stdout failed (not a closed pipe): the rest is not written, as stock's would not be.
        failed: bool,
    }

    static OUT: Mutex<Option<Out>> = Mutex::new(None);

    /// A module compile's answer is an envelope (`proto::compile`), not output: its parts are held here
    /// (`capture`) and read whole at the end (`take`).
    static CAPTURED: Mutex<Option<Vec<u8>>> = Mutex::new(None);

    pub fn capture() {
        *CAPTURED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    }

    /// The answer's output goes to stdout again.
    pub fn stop_capture() {
        *CAPTURED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// What was held of the answer.
    pub fn take() -> Vec<u8> {
        CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn with<T>(f: impl FnOnce(&mut Out) -> T) -> T {
        let mut g = OUT.lock().unwrap_or_else(|e| e.into_inner());
        let o = g.get_or_insert_with(|| Out { written: 0, sum: blake3::Hasher::new(), pos: 0, again: blake3::Hasher::new(), failed: false });
        f(o)
    }

    /// Bytes of output written so far.
    pub fn written() -> u64 {
        with(|o| o.written)
    }

    /// A new answer starts: its output is compared with what is written from its first byte.
    pub fn begin() {
        if let Some(held) = CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            held.clear();
        }
        with(|o| {
            o.pos = 0;
            o.again = blake3::Hasher::new();
        })
    }

    /// The next bytes of the answer's output.
    pub fn emit(mut bytes: &[u8]) -> Result<(), String> {
        if let Some(held) = CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            held.extend_from_slice(bytes);
            return Ok(());
        }
        with(|o| {
            if o.pos < o.written {
                let n = (o.written - o.pos).min(bytes.len() as u64) as usize;
                o.again.update(&bytes[..n]);
                o.pos += n as u64;
                bytes = &bytes[n..];
                if o.pos == o.written && o.again.finalize() != o.sum.finalize() {
                    return Err(format!("the output of the answer sent again differs from the {} bytes of it already written", o.written));
                }
            }
            if bytes.is_empty() {
                return Ok(());
            }
            if !o.failed {
                if let Err(e) = io::stdout().lock().write_all(bytes) {
                    broken_pipe(&e);
                    o.failed = true;
                }
            }
            o.sum.update(bytes);
            o.written += bytes.len() as u64;
            o.pos = o.written;
            Ok(())
        })
    }

    /// The answer's output is complete: it must cover what was written.
    pub fn finish() -> Result<(), String> {
        with(|o| {
            if o.pos < o.written {
                return Err(format!("the answer sent again has {} bytes of output, fewer than the {} already written", o.pos, o.written));
            }
            if !o.failed {
                if let Err(e) = io::stdout().lock().flush() {
                    broken_pipe(&e);
                }
            }
            Ok(())
        })
    }

    /// Stock Lean would have been killed by SIGPIPE; end the same way.
    fn broken_pipe(e: &io::Error) {
        if e.kind() == io::ErrorKind::BrokenPipe {
            // SAFETY: plain system calls on our own process.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::kill(libc::getpid(), libc::SIGPIPE);
            }
        }
    }
}

/// Exits with `code`; a negative code is the signal the process ends by, as stock ended by it (SIGABRT
/// on a stack overflow, or for a file that crashed the server): a parent that waits sees the same status,
/// a shell 128 + the signal. No core file is written.
fn end(code: i32) -> ! {
    if code < 0 {
        // SAFETY: plain system calls on our own process.
        unsafe {
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::signal(-code, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, -code);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(-code);
        }
        exit(128 - code);
    }
    exit(code);
}

fn say(text: &str) {
    for line in text.lines() {
        eprintln!("leanfast: {line}");
    }
}

/// The main module name stock Lean would use (`Lean.moduleNameOfFileName` with the working directory
/// as root): `Ok(None)` when the file is outside the working directory.
fn main_module(file: &Path, cwd: &Path) -> Result<Option<String>, String> {
    let real = fs::canonicalize(file).map_err(|e| e.to_string())?;
    let real = real.to_str().ok_or("the file path is not UTF-8")?;
    let root = fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    let mut root = root.to_str().ok_or("the working directory is not UTF-8")?.to_string();
    if !root.ends_with('/') {
        root.push('/');
    }
    let Some(rel) = real.strip_prefix(&root) else { return Ok(None) };
    let (dirs, last) = match rel.rfind('/') {
        Some(i) => (Some(&rel[..i]), &rel[i + 1..]),
        None => (None, rel),
    };
    // `FilePath.withExtension ""`: drop the last extension; a leading dot is not an extension.
    let stem = match last.rfind('.') {
        Some(0) | None => last,
        Some(i) => &last[..i],
    };
    let mut comps: Vec<&str> = dirs.map(|d| d.split('/').collect()).unwrap_or_default();
    comps.push(stem);
    join_module_name(&comps).map(Some).ok_or_else(|| "the module name cannot be written".to_string())
}

/// What a module compile writes besides the output (`lean FILE -o … -i … -c … --setup … --json`, what
/// `lake build` runs), and the root `-R` names the module from.
#[derive(Default)]
struct Compile {
    olean: Option<String>,
    ilean: Option<String>,
    c: Option<String>,
    setup: Option<String>,
    json: bool,
    root: Option<String>,
}

impl Compile {
    /// Whether the command line is a module compile (`-R` alone only names the module).
    fn any(&self) -> bool {
        self.olean.is_some() || self.ilean.is_some() || self.c.is_some() || self.setup.is_some() || self.json
    }

    /// Where the file of a section of the answer goes (`proto::compile`): `lean` derives the `.olean`
    /// parts' and the IR's names from the `-o` file (`OLeanLevel.adjustFileName`, `withExtension`).
    fn target(&self, suffix: &str) -> Option<PathBuf> {
        let o = self.olean.as_deref().map(Path::new);
        match suffix {
            ".olean" => o.map(Path::to_path_buf),
            ".olean.server" | ".olean.private" => o.map(|o| {
                let mut p = o.as_os_str().to_os_string();
                p.push(&suffix[6..]);
                PathBuf::from(p)
            }),
            ".ir" | ".ir.sig" => o.map(|o| o.with_extension(&suffix[1..])),
            ".ilean" => self.ilean.as_deref().map(PathBuf::from),
            ".c" => self.c.as_deref().map(PathBuf::from),
            _ => None,
        }
    }
}

/// The components of a Lean name as `Name.toString` writes it (`«…»` around a component that needs it).
fn name_components(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in s.chars() {
        match ch {
            '«' if !quoted && cur.is_empty() => quoted = true,
            '»' if quoted => quoted = false,
            '.' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    (!quoted && out.iter().all(|c| !c.is_empty())).then_some(out)
}

/// The `--setup` file: its JSON and the main module it names (in `CheckRequest::main_module`'s form).
/// Served only when the engine builds the same import as `lean` would: no plugins or libraries to load,
/// no imports in place of the header's, and every imported module's `.olean` the one `LEAN_PATH` finds.
fn read_setup(file: &str, lean_path: Option<&str>) -> Result<(Json, String), Unsent> {
    let not = |why: String| Unsent::NotServed(format!("--setup {file}: {why}"));
    let text = fs::read_to_string(file).map_err(|e| not(e.to_string()))?;
    let j = Json::parse(&text).map_err(not)?;
    for k in ["plugins", "dynlibs"] {
        if j.get(k).and_then(Json::as_arr).is_some_and(|a| !a.is_empty()) {
            return Err(not(format!("{k} are not supported")));
        }
    }
    if j.get("imports").is_some_and(|v| !matches!(v, Json::Null)) {
        return Err(not("imports in place of the header's are not supported".into()));
    }
    let name = j.get("name").and_then(Json::as_str).ok_or_else(|| not("no module name".into()))?;
    let comps = name_components(name).ok_or_else(|| not(format!("the module name {name} cannot be read")))?;
    let comps: Vec<&str> = comps.iter().map(String::as_str).collect();
    let main = join_module_name(&comps).ok_or_else(|| not(format!("the module name {name} cannot be written")))?;
    let dirs: Vec<&str> = lean_path.unwrap_or("").split(':').filter(|d| !d.is_empty()).collect();
    if let Some(arts) = j.get("importArts") {
        for (m, a) in arts.members() {
            let olean = a.as_arr().and_then(|a| a.first()).and_then(Json::as_arr).and_then(|a| a.first()).and_then(Json::as_str);
            let rel = name_components(m).map(|c| c.join("/") + ".olean");
            let found = rel.and_then(|rel| dirs.iter().map(|d| Path::new(d).join(&rel)).find(|p| p.exists()));
            match (olean, found) {
                (Some(o), Some(f)) if Path::new(o) == f => {}
                _ => return Err(not(format!("the .olean of {m} is not the one LEAN_PATH finds"))),
            }
        }
    }
    Ok((j, main))
}

/// Why a request could not be made: a file that stock Lean cannot read either (its message, exit 1, no
/// bug), or something of our own (70).
enum Unsent {
    AsStock(String),
    Internal(String),
    /// Not served (64), with the reason.
    NotServed(String),
}

impl From<&str> for Unsent {
    fn from(s: &str) -> Unsent {
        Unsent::Internal(s.to_string())
    }
}

impl From<String> for Unsent {
    fn from(s: String) -> Unsent {
        Unsent::Internal(s)
    }
}

/// What stock Lean prints on stderr when it cannot read `file` (IO.Error.toString, Init/System/IOError.lean):
/// errors of opening it carry libuv's code (minus errno, as a UInt32) and the name as given; reading a
/// directory carries errno and no name. None: an error not seen from stock.
fn stock_read_error(file: &str, e: &io::Error) -> Option<String> {
    let errno = e.raw_os_error()?;
    let uv = (errno as u32).wrapping_neg();
    Some(match errno {
        libc::ENOENT => format!("no such file or directory (error code: {uv})\n  file: {file}"),
        libc::EACCES => format!("permission denied (error code: {uv})\n  file: {file}"),
        libc::ENOTDIR => format!("inappropriate type (error code: {uv}, not a directory)\n  file: {file}"),
        libc::ELOOP => format!("invalid argument (error code: {uv}, too many symbolic links encountered)\n  file: {file}"),
        libc::EISDIR => format!("inappropriate type (error code: {errno}, is a directory)"),
        _ => return None,
    })
}

fn request_msg(arg: &OsStr, options: &[String], compile: &Compile) -> Result<CheckMsg, Unsent> {
    let file = arg.to_str().ok_or("the file name is not UTF-8")?;
    let contents = fs::read(file).map_err(|e| match stock_read_error(file, &e) {
        Some(m) => Unsent::AsStock(m),
        None => Unsent::Internal(format!("cannot read the file: {e}")),
    })?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd_str = cwd.to_str().ok_or("the working directory is not UTF-8")?;
    let mut env = Vec::new();
    for (k, v) in std::env::vars_os() {
        let Some(name) = k.to_str() else { continue };
        if name.starts_with("LEAN") && !name.starts_with("LEANFAST_") {
            let value = v.into_string().map_err(|_| format!("{name} is not UTF-8"))?;
            env.push((name.to_string(), value));
        }
    }
    env.sort();
    let lean_path = env.iter().find(|(k, _)| k == "LEAN_PATH").map(|(_, v)| v.as_str());
    let setup = compile.setup.as_deref().map(|f| read_setup(f, lean_path)).transpose()?;
    let main_module = match (&setup, &compile.root) {
        (Some((_, name)), _) => Some(name.clone()),
        (None, Some(root)) => main_module(Path::new(file), Path::new(root))?,
        (None, None) => main_module(Path::new(file), &cwd)?,
    };
    // `-DNAME=VALUE` per option, in order, then the file
    let mut argv: Vec<String> = options.iter().map(|o| format!("-D{o}")).collect();
    if compile.any() {
        let spec = Json::obj()
            .with("o", compile.olean.is_some())
            .with("i", compile.ilean.is_some())
            .with("c", compile.c.is_some())
            .with("json", compile.json)
            .with("setup", setup.map(|(j, _)| j).unwrap_or(Json::Null));
        argv.push(format!("{}{spec}", proto::COMPILE_ARG));
    }
    argv.push(file.to_string());
    Ok(CheckMsg { argv, cwd: cwd_str.to_string(), env, main_module, contents })
}

/// How one try to get an answer from a server ended.
enum Attempt {
    Verdict(i32, Vec<u8>),
    /// No verdict, on purpose: print the reason, exit with the code.
    NoVerdict(i32, String),
    /// An answer that makes no sense: nothing would come of sending it again.
    Bad(String),
    /// No answer from this try: send the request again. `beat`: the server sent a heartbeat for it,
    /// so it was alive and had the request. `ran`: it said that the request's check runs
    /// (`Response::Running`). `broken`: the connection broke after the request was written, without
    /// an orderly answer (with `ran`: while its check ran).
    Again { beat: bool, ran: bool, broken: bool, why: String },
}

fn final_answer(response: Result<Response, proto::ProtoError>) -> Option<Attempt> {
    Some(match response {
        Err(e) => Attempt::Bad(e.to_string()),
        Ok(Response::Heartbeat | Response::Running) => return None,
        Ok(Response::Verdict { exit_code, stdout }) => Attempt::Verdict(exit_code, stdout),
        Ok(Response::Killed { exit_code, reason }) => Attempt::NoVerdict(exit_code, reason),
        Ok(Response::Retry { reason, .. }) => Attempt::Again { beat: false, ran: false, broken: false, why: format!("the server answered retry: {reason}") },
        Ok(Response::RetryRan { reason, ran_ms, .. }) => {
            RAN_MS.fetch_max(ran_ms, std::sync::atomic::Ordering::SeqCst);
            Attempt::Again { beat: false, ran: false, broken: false, why: format!("the server answered retry: {reason} (its check ran {:.1} s in all)", ran_ms as f64 / 1000.0) }
        }
        Ok(Response::Error(e)) => Attempt::Bad(format!("the server answered an error: {e}")),
        Ok(Response::Text(_)) => Attempt::Bad("the server sent an unexpected answer".into()),
        // read by the transports before a final answer
        Ok(Response::Chunk(_)) => Attempt::Bad("the server sent part of an output out of place".into()),
    })
}

fn over_socket(stream: &mut UnixStream, frame: &[u8], stall_ms: u64) -> Attempt {
    if let Err(e) = stream.write_all(frame) {
        return Attempt::Again { beat: false, ran: false, broken: false, why: format!("socket write: {e}") };
    }
    if stall_ms > 0 {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(stall_ms)));
    }
    let (mut beat, mut ran) = (false, false);
    loop {
        let payload = match proto::read_frame(stream, proto::RESPONSE_MAGIC) {
            Ok(p) => p,
            Err(e) => {
                return match e.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                        Attempt::Again { beat, ran, broken: false, why: format!("no sign of life from the server for {stall_ms} ms") }
                    }
                    io::ErrorKind::InvalidData => Attempt::Bad(format!("socket read: {e}")),
                    // A connection that breaks before any frame may have been made to a server as it left.
                    _ => Attempt::Again { beat, ran, broken: true, why: format!("the connection to the server broke: {e}") },
                };
            }
        };
        let response = Response::decode(&payload);
        drop(payload);
        ran |= matches!(response, Ok(Response::Running));
        if let Ok(Response::Chunk(part)) = &response {
            if let Err(why) = out::emit(part) {
                return Attempt::Bad(why);
            }
            beat = true;
            continue;
        }
        if let Some(a) = final_answer(response) {
            return match a {
                Attempt::Again { why, .. } => Attempt::Again { beat, ran, broken: false, why },
                a => a,
            };
        }
        beat = true;
    }
}

fn over_spool(spool: &Path, socket: Option<&Path>, frame: &[u8], stall_ms: u64) -> Attempt {
    let sent = platform::now_ms();
    let alive = spool.join("alive");
    // The live server's process id and start, as it writes them into `alive`.
    let server = || {
        let fresh = match fs::metadata(&alive) {
            Ok(m) => stall_ms == 0 || platform::now_ms().saturating_sub(platform::mtime_ms(&m)) < stall_ms,
            Err(_) => false,
        };
        if fresh {
            fs::read_to_string(&alive).ok()
        } else {
            None
        }
    };
    let again = |broken: bool, why: &str| Attempt::Again { beat: false, ran: false, broken, why: why.to_string() };
    // empty: caught as an older server rewrote it (`fs::write` truncates first)
    let Some(first) = server().filter(|t| !t.trim().is_empty()) else { return again(false, "spool: no live server") };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let name = format!("{}-{nanos}", std::process::id());
    let tmp = spool.join("req").join(format!("{name}.tmp"));
    let req = spool.join("req").join(format!("{name}.req"));
    let rep = spool.join("rep").join(format!("{name}.rep"));
    // the server's sign that the check runs (`proto::BEATS_ENV`): looked for until seen, as the next
    // server empties `rep/` when it starts
    let run = spool.join("rep").join(format!("{name}.run"));
    let mut ran = false;
    if let Err(e) = fs::write(&tmp, frame).and_then(|_| fs::rename(&tmp, &req)) {
        let _ = fs::remove_file(&tmp);
        return again(false, &format!("spool write: {e}"));
    }
    let start = Instant::now();
    let mut last_look = start;
    // Its server was seen alive with the request after it was sent: as a heartbeat over the socket,
    // the wait for an answer starts again when it ends.
    let mut beat = false;
    loop {
        if !ran && run.exists() {
            ran = true;
            let _ = fs::remove_file(&run);
        }
        match fs::File::open(&rep) {
            Ok(f) => {
                // complete once it is there (renamed into place); read from the open file
                let _ = fs::remove_file(&rep);
                return match spool_reply(f) {
                    // "retry" (it stops, say): it had the request all this time
                    Attempt::Again { broken, why, .. } => Attempt::Again { beat: true, ran, broken, why },
                    a => a,
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return again(false, &format!("spool read: {e}")),
        }
        let waited = start.elapsed();
        std::thread::sleep(if waited < Duration::from_millis(20) {
            Duration::from_micros(200)
        } else if waited < Duration::from_secs(2) {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(5)
        });
        if last_look.elapsed() >= Duration::from_secs(1) {
            last_look = Instant::now();
            // A new server empties the request directory when it starts: ours will not be answered.
            let now = server();
            if now.as_ref() == Some(&first) {
                beat = true;
            } else if now.as_deref().is_some_and(|t| t.trim().is_empty()) {
                // caught as it was rewritten: no other server; look again
            } else {
                let _ = fs::remove_file(&req);
                // A server that left on purpose (a restart, for memory say) answered "retry", or would
                // have: no sign that this request brings servers down.
                // the sign of a restart carries the process id alone
                let pid = first.split_whitespace().next().unwrap_or("");
                let (broken, why) = if restart::left_on_purpose_since(socket, Some(spool), sent, Some(pid)) {
                    (false, "spool: the server left for a restart")
                } else if now.is_some() {
                    (true, "spool: another server took over")
                } else {
                    (true, "spool: the server stopped")
                };
                return Attempt::Again { beat, ran, broken, why: why.into() };
            }
        }
    }
}

/// The answer in a spool reply file: one final frame, after the parts of a verdict's output
/// (`Response::Chunk`), which go to stdout as they are read.
fn spool_reply(f: fs::File) -> Attempt {
    let mut r = io::BufReader::with_capacity(1 << 20, f);
    loop {
        let payload = match proto::read_frame(&mut r, proto::RESPONSE_MAGIC) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Attempt::Bad("spool: the reply ends early".into()),
            Err(e) => return Attempt::Bad(format!("spool read: {e}")),
        };
        let response = Response::decode(&payload);
        drop(payload);
        if let Ok(Response::Chunk(part)) = &response {
            if let Err(why) = out::emit(part) {
                return Attempt::Bad(why);
            }
            continue;
        }
        let a = final_answer(response).unwrap_or_else(|| Attempt::Bad("the server sent an unexpected answer".into()));
        let mut more = [0u8; 1];
        return match io::Read::read(&mut r, &mut more) {
            Ok(0) => a,
            Ok(_) => Attempt::Bad("spool: bytes after the reply".into()),
            Err(e) => Attempt::Bad(format!("spool read: {e}")),
        };
    }
}

fn attempt(s: &Settings, frame: &[u8]) -> Attempt {
    // whatever an earlier try wrote of an output, this one's is compared with it from its start
    out::begin();
    let none = |why: String| Attempt::Again { beat: false, ran: false, broken: false, why };
    let spool = || match &s.spool {
        Some(dir) => over_spool(dir, s.socket.as_deref(), frame, s.stall_ms),
        None => none("no spool directory configured".to_string()),
    };
    match s.transport.as_str() {
        "spool" => spool(),
        mode => {
            let Some(path) = &s.socket else {
                return if mode == "socket" { none("no socket configured".into()) } else { spool() };
            };
            match UnixStream::connect(path) {
                Ok(mut stream) => {
                    let sent = platform::now_ms();
                    // the server's process id and start as it last wrote them, for a connection made as
                    // it left: its record names it
                    let server = s.spool.as_ref().and_then(|d| fs::read_to_string(d.join("alive")).ok());
                    match over_socket(&mut stream, frame, s.stall_ms) {
                        // a server that left on purpose (a restart, for memory say) is no broken one
                        Attempt::Again { beat, ran, broken: true, why }
                            if restart::left_on_purpose_since(Some(path), None, sent, server.as_deref()) =>
                        {
                            Attempt::Again { beat, ran, broken: false, why: format!("{why} (the server left for a restart)") }
                        }
                        a => a,
                    }
                }
                Err(e) if mode == "socket" || s.spool.is_none() => none(format!("cannot connect: {e}")),
                // A server left for a restart and the next has not started yet (it removes the sign):
                // its socket comes back; the spool would only reach the server that is leaving.
                // Only for a socket that is gone or refuses (a sandbox that forbids it says so otherwise),
                // and a sign of the last minute.
                Err(e)
                    if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                        && restart::marked_ms(Some(path), s.spool.as_deref())
                            .is_some_and(|t| platform::now_ms().saturating_sub(t) < RESTART_SIGN_MS) =>
                {
                    none(format!("cannot connect: {e}; the server is restarting"))
                }
                // The socket is missing or the sandbox forbids it: try the file transport.
                Err(_) => spool(),
            }
        }
    }
}

/// Where the client sends its requests, for the line it ends with.
fn server_name(s: &Settings) -> String {
    let socket = s.socket.as_ref().map(|p| p.display().to_string());
    let spool = s.spool.as_ref().map(|p| format!("spool {}", p.display()));
    match s.transport.as_str() {
        "spool" => spool,
        "socket" => socket,
        _ => socket.or(spool),
    }
    .unwrap_or_else(|| "(none configured)".to_string())
}

/// How the requests to one server ended.
enum End {
    Verdict(i32, Vec<u8>),
    /// The server's own answer without a verdict (stopped, or an internal error: 70).
    NoVerdict(i32, String),
    /// No answer that counts: 70 (nonsense, or the server kept ending with the request) or 75 (none
    /// within the wait).
    Failed(i32, String),
    /// 70: the server kept ending while it had the request. Never sent to another server: a file that
    /// brings a server down would take that one down too.
    Ended(String),
}

/// `limit`: ends of the server while the request's check ran before it is given up (`End::Ended`):
/// `BROKEN_LIMIT`, 1 for the last run alone.
fn ask_one(s: &Settings, msg: &CheckMsg, suspect: bool, wait: Duration, told: Duration, limit: u32) -> End {
    let mut since = Instant::now();
    let mut pause = Duration::from_millis(50);
    let (mut broken, mut queued, mut strays) = (0, 0, 0);
    loop {
        // again each time: with the run time the servers before said (`RAN_MS`)
        let frame = check_frame(msg, suspect);
        match attempt(s, &frame) {
            Attempt::Verdict(code, out) => return End::Verdict(code, out),
            Attempt::NoVerdict(code, reason) => return End::NoVerdict(code, reason),
            Attempt::Bad(why) => return End::Failed(EX_SOFTWARE, internal(&why)),
            Attempt::Again { beat, ran, broken: b, why } => {
                if s.debug {
                    eprintln!("leanfast: sending the request again: {why}{}", if b && beat && !ran { " (it was queued)" } else { "" });
                }
                // an end counts against the request only if its check was running: one while it was
                // queued is another check's (or none's), and is counted apart, with a far higher limit
                let (n, limit, while_) = match (b, ran, beat) {
                    (true, true, _) => (&mut broken, limit, "while this request's check ran"),
                    (true, false, true) => (&mut queued, QUEUED_LIMIT, "while this request was queued"),
                    (true, false, false) => (&mut strays, STRAY_LIMIT, "before it said anything of this request"),
                    (false, _, _) => (&mut 0, u32::MAX, ""),
                };
                *n += 1;
                if *n >= limit {
                    return End::Ended(internal(&format!("the server ended {n} times {while_} ({why})")));
                }
                // A server that worked on the request is alive: the wait for an answer starts again.
                if beat {
                    since = Instant::now();
                    pause = Duration::from_millis(50);
                }
            }
        }
        let left = wait.saturating_sub(since.elapsed());
        if left.is_zero() {
            let secs = told.as_secs_f64();
            return End::Failed(EX_TEMPFAIL, format!("no verdict: the server at {} did not answer within {secs} s", server_name(s)));
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

fn internal(why: &str) -> String {
    format!("internal error: {why}; this file could not be checked")
}

/// Files a bundle for an answer that was not a verdict (or a verdict that took a failover); returns the
/// line to print, if any.
fn file_bug(s: &Settings, msg: Option<&CheckMsg>, file: &str, code: i32, reason: &str) -> Option<String> {
    let dir = s.bug_dir.as_ref()?;
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    let lean_path = std::env::var("LEAN_PATH").ok();
    let report = lf_core::bugs::Report {
        origin: "client",
        kind: "no-answer",
        file,
        contents: msg.map(|m| m.contents.as_slice()),
        argv: &argv,
        cwd: &cwd,
        lean_path: lean_path.as_deref(),
        toolchain_id: &s.toolchain_id,
        deps_fingerprint: &s.deps_fingerprint,
        exit_code: code,
        reason,
        request_id: None,
        check_id: None,
        log: None,
        attach: None,
        extra: &[],
    };
    Some(match lf_core::bugs::file(dir, &s.bug_limits, &report) {
        Ok(f) => f.line(),
        Err(e) => format!("bug not filed: {e}"),
    })
}

/// The id in a `bug filed: ID (DIR)` line of a server's answer.
fn filed_by_server(reason: &str) -> Option<&str> {
    reason.lines().find_map(|l| l.strip_prefix("bug filed: ")).map(|r| r.split(' ').next().unwrap_or(r))
}

/// The run time of this request's check in servers that left before answering it, as the last of
/// them said (`proto::Response::RetryRan`).
static RAN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The frame of a check request: the client reads `Response::Running` (`proto::BEATS_ENV`) and an
/// output in parts (`proto::CHUNKS_ENV`); the run time so far goes with it (`proto::RAN_ENV`); a
/// suspect runs alone and isolated (`proto::SUSPECT_ENV`).
fn check_frame(msg: &CheckMsg, suspect: bool) -> Vec<u8> {
    let mut m = msg.clone();
    m.env.push((proto::BEATS_ENV.to_string(), "1".to_string()));
    m.env.push((proto::CHUNKS_ENV.to_string(), "1".to_string()));
    m.env.push((proto::RAN_ENV.to_string(), RAN_MS.load(std::sync::atomic::Ordering::SeqCst).to_string()));
    if suspect {
        m.env.push((proto::SUSPECT_ENV.to_string(), "1".to_string()));
    }
    Request::Check(m).encode()
}

/// Sends a file that crashed or stalled `from` to `to` as a suspect (`proto::SUSPECT_ENV`), once. Its
/// verdict is the answer; without one, the first server's answer stands. Either way a bug is filed.
/// `to` may be `from` itself: the last run, alone, of a request whose check ran each time the server
/// ended (`End::Ended`), before it is given up; one more end while it runs gives it up.
#[allow(clippy::too_many_arguments)]
fn hand_over(from: &Settings, to: &Settings, msg: &CheckMsg, file: &str, code: i32, reason: &str, wait: Duration, told: Duration) -> (i32, Vec<u8>) {
    let first = reason.lines().next().unwrap_or("");
    let same = server_name(to) == server_name(from);
    let limit = if same { 1 } else { BROKEN_LIMIT };
    let as_what = if same { "run alone once more" } else { "as a suspect" };
    match ask_one(to, msg, true, wait, told, limit) {
        End::Verdict(c, out) => {
            let why = if same {
                format!("answered by {} when {as_what}: {first}", server_name(to))
            } else {
                format!("answered by {} {as_what} after {}: {first}", server_name(to), server_name(from))
            };
            let line = file_bug(from, Some(msg), file, c, &why).or(filed_by_server(reason).map(|id| format!("bug filed: {id}")));
            eprintln!("leanfast: {why}{}", line.map(|l| format!("; {l}")).unwrap_or_default());
            (c, out)
        }
        // run alone once more by the same server, it answered (stopped it, or found it crashed the
        // server): that answer is the request's
        End::NoVerdict(c, r) if same => {
            say(reason);
            let line = filed_by_server(&r).is_none().then(|| file_bug(from, Some(msg), file, c, &format!("{first}; {as_what}: {}", r.lines().next().unwrap_or("")))).flatten();
            no_verdict(c, &[Some(r), line].into_iter().flatten().collect::<Vec<_>>().join("\n"));
        }
        End::NoVerdict(_, r) | End::Failed(_, r) | End::Ended(r) => {
            say(reason);
            let note = if same {
                format!("{as_what} by {}: {}", server_name(to), r.lines().next().unwrap_or(""))
            } else {
                format!("handed over to {} {as_what}: {}", server_name(to), r.lines().next().unwrap_or(""))
            };
            let bug = file_bug(from, Some(msg), file, code, &format!("{first}; {note}"));
            no_verdict(code, &[Some(note), bug].into_iter().flatten().collect::<Vec<_>>().join("\n"));
        }
    }
}

fn ask_server(s: &Settings, arg: &OsStr, options: &[String], compile: &Compile) -> (i32, Vec<u8>) {
    let file = arg.to_string_lossy().into_owned();
    let msg = match request_msg(arg, options, compile) {
        Ok(m) => m,
        Err(Unsent::AsStock(text)) => {
            eprintln!("{text}");
            end(1);
        }
        Err(Unsent::NotServed(why)) => no_verdict(EX_USAGE, &format!("not served: {why}")),
        Err(Unsent::Internal(why)) => {
            let reason = internal(&why);
            let bug = file_bug(s, None, &file, EX_SOFTWARE, &reason);
            no_verdict(EX_SOFTWARE, &[Some(reason), bug].into_iter().flatten().collect::<Vec<_>>().join("\n"));
        }
    };
    if s.socket.is_none() && s.spool.is_none() {
        let mut line = "no verdict: no server is configured (set LEANFAST_SOCKET or LEANFAST_CONFIG)".to_string();
        if let Some(e) = &s.config_error {
            line.push_str(&format!("; the configuration was not used: {e}"));
        }
        no_verdict(EX_TEMPFAIL, &line);
    }
    let mut servers = vec![s.clone()];
    for sock in &s.failover {
        servers.push(Settings { socket: Some(sock.clone()), spool: None, transport: "socket".into(), ..s.clone() });
    }
    let start = Instant::now();
    let total = Duration::from_millis(s.wait_ms);
    // What went wrong before, per server: its name and the answer.
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut server_filed: Option<String> = None;
    for (i, t) in servers.iter().enumerate() {
        let last = i + 1 == servers.len();
        let left = total.saturating_sub(start.elapsed());
        let wait = if last { left } else { left.min(Duration::from_millis(s.failover_wait_ms)) };
        let end = ask_one(t, &msg, false, wait, if last { total } else { wait }, BROKEN_LIMIT);
        let summary = |why: &str| why.lines().next().unwrap_or("").to_string();
        let earlier = || failures.iter().map(|(n, w)| format!("{n}: {w}")).collect::<Vec<_>>().join("; ");
        // A file that crashed or stalled the first server goes to the next one once, as a suspect that it
        // runs alone and isolated, and never further: a known crasher would take the other one down too.
        if i == 0 && !last {
            let handed = match &end {
                End::NoVerdict(code, reason) if proto::crashed_or_stalled(*code, reason) => Some((*code, reason.clone())),
                End::Ended(why) => Some((EX_SOFTWARE, why.clone())),
                _ => None,
            };
            if let Some((code, reason)) = handed {
                return hand_over(s, &servers[1], &msg, &file, code, &reason, total.saturating_sub(start.elapsed()), total);
            }
        }
        match end {
            End::Verdict(code, out) => {
                if !failures.is_empty() {
                    let reason = format!("answered by {} after {}", server_name(t), earlier());
                    let line = file_bug(s, Some(&msg), &file, code, &reason).or(server_filed.map(|id| format!("bug filed: {id}")));
                    eprintln!("leanfast: {reason}{}", line.map(|l| format!("; {l}")).unwrap_or_default());
                }
                return (code, out);
            }
            End::NoVerdict(code, reason) if code != EX_SOFTWARE || last => {
                if failures.is_empty() || filed_by_server(&reason).is_some() {
                    no_verdict(code, &reason);
                }
                let all = format!("{}; then {}: {}", earlier(), server_name(t), summary(&reason));
                say(&reason);
                no_verdict(code, &file_bug(s, Some(&msg), &file, code, &all).unwrap_or_default());
            }
            End::NoVerdict(code, reason) => {
                if let Some(id) = filed_by_server(&reason) {
                    server_filed = Some(id.to_string());
                }
                let _ = code;
                failures.push((server_name(t), summary(&reason)));
            }
            // never without a verdict for "the server ended" before the request ran alone once more: in
            // the solo lane, isolated, with nothing beside it to take the server down; the whole wait
            End::Ended(why) => {
                let why = if failures.is_empty() { why } else { format!("{why} (before: {})", earlier()) };
                return hand_over(t, t, &msg, &file, EX_SOFTWARE, &why, total, total);
            }
            End::Failed(code, why) if last => {
                let all = if failures.is_empty() { why.clone() } else { format!("{why} (before: {})", earlier()) };
                let bug = file_bug(s, Some(&msg), &file, code, &all);
                no_verdict(code, &[Some(why), bug].into_iter().flatten().collect::<Vec<_>>().join("\n"));
            }
            End::Failed(_, why) => failures.push((server_name(t), why)),
        }
    }
    unreachable!("the last server always ends the request")
}

/// The file of `lean [-j N | -jN | --threads=N | -M N | -MN | --memory N | --memory=N]... FILE`; anything
/// else is not served. The memory options are accepted and ignored (docs/differences.md).
/// Why a command line is not checked.
enum Usage {
    /// Not served (64), with the reason.
    NotServed(String),
    /// What stock prints on stderr for it, with exit 1: an option whose value is not a number.
    AsStock(String),
}

fn file_argument(args: &[OsString]) -> Result<(&OsString, Vec<String>, Compile), Usage> {
    // As stock's: digits only, any length.
    let number = |v: &[u8]| !v.is_empty() && v.iter().all(u8::is_ascii_digit);
    // Stock names the short option, whichever spelling was used.
    let letter = |a: &[u8]| if a.starts_with(b"-j") || a.starts_with(b"--threads") { 'j' } else { 'M' };
    let not_numeric = |a: &[u8]| Usage::AsStock(format!("error: expected numeric argument for option '-{}'", letter(a)));
    let not_served = |why: String| Usage::NotServed(why);
    let mut file = None;
    let mut options = Vec::new();
    // `-D NAME=VALUE` or `-DNAME=VALUE`, as stock's getopt takes it
    let option = |v: &OsString| -> Result<String, Usage> {
        let o = v.to_str().ok_or_else(|| not_served("a -D option that is not UTF-8".into()))?;
        match o.find('=') {
            Some(i) if i > 0 && !o.contains('\0') => Ok(o.to_string()),
            _ => Err(not_served(format!("the option -D {o} is not NAME=VALUE"))),
        }
    };
    let mut compile = Compile::default();
    // the file options of a module compile, as stock's getopt takes them: `-o F`, `-oF`, `--o=F`, and the
    // same for -i, -c, -R/--root and --setup
    let file_opts: [(&[u8], &[u8]); 5] = [(b"-o", b"--o"), (b"-i", b"--i"), (b"-c", b"--c"), (b"-R", b"--root"), (b"", b"--setup")];
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_encoded_bytes();
        let mut value: Option<(usize, OsString)> = None;
        for (k, (short, long)) in file_opts.iter().enumerate() {
            let v = if (!short.is_empty() && a == *short) || a == *long {
                i += 1;
                Some(args.get(i).cloned().ok_or_else(|| not_served(format!("{} needs a value", String::from_utf8_lossy(a))))?)
            } else if let Some(v) = a.strip_prefix(*long).and_then(|r| r.strip_prefix(b"=")) {
                Some(OsString::from(String::from_utf8_lossy(v).into_owned()))
            } else if !short.is_empty() && a.len() > 2 && a.starts_with(short) {
                Some(OsString::from(String::from_utf8_lossy(&a[2..]).into_owned()))
            } else {
                None
            };
            if let Some(v) = v {
                value = Some((k, v));
                break;
            }
        }
        if let Some((k, v)) = value {
            let v = v.into_string().map_err(|_| not_served("a file option that is not UTF-8".into()))?;
            *[&mut compile.olean, &mut compile.ilean, &mut compile.c, &mut compile.root, &mut compile.setup][k] = Some(v);
        } else if a == b"--json" {
            compile.json = true;
        } else if a == b"-D" {
            match args.get(i + 1) {
                Some(v) => options.push(option(v)?),
                None => return Err(not_served("-D needs a value".into())),
            }
            i += 1;
        } else if a.len() > 2 && a.starts_with(b"-D") {
            options.push(option(&OsString::from(args[i].to_str().map(|s| &s[2..]).unwrap_or("")))?);
        } else if [&b"-j"[..], b"--threads", b"-M", b"--memory"].contains(&a) {
            // The next argument is the value whatever it is, as for stock's getopt.
            match args.get(i + 1) {
                Some(n) if number(n.as_encoded_bytes()) => i += 1,
                Some(_) => return Err(not_numeric(a)),
                None => return Err(not_served(format!("{} needs a value", args[i].to_string_lossy()))),
            }
        } else if let Some(n) = [&b"-j"[..], b"--threads=", b"-M", b"--memory="].iter().find_map(|p| a.strip_prefix(*p)) {
            if !number(n) {
                return Err(not_numeric(a));
            }
        } else if a.starts_with(b"-") {
            return Err(not_served(format!("the option {} is not supported", args[i].to_string_lossy())));
        } else if file.replace(&args[i]).is_some() {
            return Err(not_served("more than one file".into()));
        }
        i += 1;
    }
    Ok((file.ok_or_else(|| not_served("no file".into()))?, options, compile))
}

const SERVED_OPTIONS: &str = ", with at most -D NAME=VALUE, -DNAME=VALUE, -j N, -jN, --threads N, --threads=N, -M N, -MN, --memory N or --memory=N, and a module compile's -o, -i, -c, -R/--root, --setup and --json";

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (file, options, compile) = file_argument(&args).unwrap_or_else(|u| match u {
        // The thread count does not change Lean's answer, so the server checks with its own.
        Usage::NotServed(why) => no_verdict(EX_USAGE, &format!("not served: {why}; only `lean FILE` is served{SERVED_OPTIONS}")),
        Usage::AsStock(text) => {
            eprintln!("{text}");
            end(1);
        }
    });
    let s = settings();
    if compile.any() {
        out::capture();
    }
    // the rest of the output (all of it, unless it came in parts)
    let (code, stdout) = ask_server(&s, file, &options, &compile);
    if compile.any() {
        let mut answer = out::take();
        answer.extend_from_slice(&stdout);
        let output = match proto::compile::decode(&answer) {
            Some(sections) => {
                let mut output: &[u8] = &[];
                for (name, data) in sections {
                    if name == "stdout" {
                        output = data;
                    } else if let Err(why) = write_compiled(&compile, &name, data) {
                        no_verdict(EX_SOFTWARE, &internal(&why));
                    }
                }
                output.to_vec()
            }
            None if answer.starts_with(proto::compile::MAGIC) => no_verdict(EX_SOFTWARE, &internal("the answer of the module compile is cut")),
            None => answer,
        };
        out::stop_capture();
        if let Err(why) = out::emit(&output).and_then(|()| out::finish()) {
            no_verdict(EX_SOFTWARE, &internal(&why));
        }
        end(code);
    }
    if let Err(why) = out::emit(&stdout).and_then(|()| out::finish()) {
        no_verdict(EX_SOFTWARE, &internal(&why));
    }
    end(code);
}

/// Writes a file of a module compile's answer where the command line says, whole or not at all.
fn write_compiled(compile: &Compile, suffix: &str, data: &[u8]) -> Result<(), String> {
    let path = compile.target(suffix).ok_or_else(|| format!("the answer has a {suffix} file that the command line does not ask for"))?;
    let mut tmp = path.clone().into_os_string();
    tmp.push(format!(".leanfast-{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let done = fs::write(&tmp, data).and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = done {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    Ok(())
}
