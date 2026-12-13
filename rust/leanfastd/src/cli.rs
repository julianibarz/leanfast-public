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
  leanfastd serve --config FILE [--require-read-only-config]
                                         run the server; --require-read-only-config: refuse to
                                         start while this user could change the configuration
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
    read_only_config: bool,
    rest: Vec<String>,
}

fn parse(args: &[String]) -> Args {
    let mut a = Args { config: None, socket: None, limit: None, reset: false, clear: false, out: None, bug_dir: None, read_only_config: false, rest: Vec::new() };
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
            "--require-read-only-config" => a.read_only_config = true,
            _ => a.rest.push(x.clone()),
        }
    }
    a
}

fn config_path(a: &Args) -> PathBuf {
    a.config
        .clone()
        .or_else(|| std::env::var_os("LEANFAST_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| fail("--config FILE (or LEANFAST_CONFIG) is required"))
}

fn config(a: &Args) -> Config {
    Config::load(&config_path(a)).unwrap_or_else(|e| fail(&e))
}

/// `serve --require-read-only-config`: why this process could change its own configuration, if it
/// could. Code being checked runs as the server's user; a configuration it can write (the file, or a
/// directory on its path, where the file could be replaced) is one it can loosen for the next start.
/// The requirement is a command-line flag, not a setting: whoever can write the file could remove a
/// setting. Both the path as given and the path its links lead to are looked at.
pub fn config_writable_by_me(path: &std::path::Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().ok()?.join(path) };
    let mut paths = vec![abs.clone()];
    if let Ok(real) = std::fs::canonicalize(&abs) {
        if real != abs {
            paths.push(real);
        }
    }
    // SAFETY: plain system call.
    let me = unsafe { libc::geteuid() };
    let writable = |p: &std::path::Path| {
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return true };
        // SAFETY: a valid C string; AT_EACCESS checks with the effective ids.
        unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), libc::W_OK, libc::AT_EACCESS) == 0 }
    };
    for p in &paths {
        if writable(p) {
            return Some(format!("{} can be written by this user (uid {me})", p.display()));
        }
        let mut child = p.as_path();
        while let Some(dir) = child.parent() {
            if writable(dir) {
                // in a sticky directory (/tmp) only the owner of an entry may rename or remove it
                let sticky = std::fs::metadata(dir).is_ok_and(|m| m.mode() & libc::S_ISVTX as u32 != 0);
                let owned = std::fs::symlink_metadata(child).map_or(true, |m| m.uid() == me);
                if !sticky || owned {
                    return Some(format!("{} can be written by this user (uid {me}): {} could be replaced", dir.display(), child.display()));
                }
            }
            child = dir;
        }
    }
    None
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

/// `no_retention`, before anything else runs: no core dumps (a core holds the files in flight), and what
/// an earlier configuration of this store left that holds submitted text is deleted: the engine's
/// command states (`STORE/commands`), the audit's records (`STORE/audit`, each holds its file), the
/// pipe engine's request files (`STORE/pipe-scratch`) and the files kept from solo runs for bug bundles
/// (`STORE/crash`, `crashlog::bytes_file`): their contents, not the directories (see `empty_dir`).
fn no_retention_at_start(cfg: &Config) {
    if cfg.no_retention_keep_cores {
        lf_core::platform::write_stderr("leanfastd: no_retention: core dumps kept (no_retention_keep_cores): a core holds the files in flight\n");
    } else {
        let off = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: plain system call on a local struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &off) } != 0 {
            lf_core::platform::write_stderr("leanfastd: no_retention: core dumps could not be turned off\n");
        }
    }
    for d in ["commands", "audit", "pipe-scratch", "crash"] {
        let p = cfg.store.join(d);
        match empty_dir(&p) {
            Ok(0) => {}
            Ok(n) => lf_core::platform::write_stderr(&format!("leanfastd: no_retention: deleted {n} entries in {}\n", p.display())),
            Err(e) => {
                eprintln!("leanfastd: no_retention: {}: {e}", p.display());
                exit(1)
            }
        }
    }
}

/// Deletes what `dir` holds, never `dir` itself (it can be a mount point: a service unit's `ReadOnlyPaths`
/// bind-mounts it, and removing it fails with EBUSY). Returns how many entries were deleted. A missing or
/// unreadable directory holds nothing this process could hand out. Entries that cannot be deleted
/// (read-only, busy) are an error only while they are still there to be read.
fn empty_dir(dir: &std::path::Path) -> Result<usize, String> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => return Ok(0),
        Err(e) => return Err(format!("cannot read: {e}")),
    };
    let mut deleted = 0;
    let mut failed: Option<String> = None;
    for entry in rd {
        let entry = entry.map_err(|e| format!("cannot read: {e}"))?;
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let r = if is_dir { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        match r {
            Ok(()) => deleted += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                failed.get_or_insert_with(|| format!("cannot delete {}: {e}", path.display()));
            }
        }
    }
    match failed {
        None => Ok(deleted),
        Some(why) => match std::fs::read_dir(dir).map(|mut rd| rd.next().is_some()) {
            // still there to be read: retained submissions this configuration promised not to keep
            Ok(true) => Err(why),
            Ok(false) | Err(_) => Ok(deleted),
        },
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
            if a.read_only_config {
                if let Some(why) = config_writable_by_me(&config_path(&a)) {
                    fail(&format!("--require-read-only-config: {why}"));
                }
            }
            let cfg = config(&a);
            if cfg.no_retention {
                no_retention_at_start(&cfg);
            }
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

#[cfg(test)]
mod empty_dir_tests {
    use super::empty_dir;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lf-empty-dir-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn chmod(p: &std::path::Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn is_root() -> bool {
        // SAFETY: plain system call.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn empties_but_keeps_the_directory() {
        let d = tmp("keep");
        std::fs::write(d.join("a"), b"x").unwrap();
        std::fs::create_dir_all(d.join("sub/deeper")).unwrap();
        std::fs::write(d.join("sub/deeper/b"), b"y").unwrap();
        assert_eq!(empty_dir(&d), Ok(2));
        assert!(d.is_dir() && std::fs::read_dir(&d).unwrap().next().is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn missing_directory_is_fine() {
        let d = tmp("missing").join("nope");
        assert_eq!(empty_dir(&d), Ok(0));
    }

    /// As a read-only bind mount of an empty directory (systemd `ReadOnlyPaths`): nothing to delete, no error.
    #[test]
    fn empty_read_only_directory_is_fine() {
        let d = tmp("ro-empty");
        chmod(&d, 0o555);
        assert_eq!(empty_dir(&d), Ok(0));
        chmod(&d, 0o755);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Retained content that cannot be deleted and can still be read is an error.
    #[test]
    fn undeletable_readable_content_is_an_error() {
        if is_root() {
            return; // root deletes in a 0555 directory
        }
        let d = tmp("ro-full");
        std::fs::write(d.join("kept"), b"submitted text").unwrap();
        chmod(&d, 0o555);
        let r = empty_dir(&d);
        chmod(&d, 0o755);
        assert!(r.is_err(), "{r:?}");
        assert!(d.join("kept").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Content in a directory this process cannot read cannot be handed out either.
    #[test]
    fn unreadable_directory_is_fine() {
        if is_root() {
            return;
        }
        let d = tmp("unreadable");
        std::fs::write(d.join("kept"), b"x").unwrap();
        chmod(&d, 0o311);
        let r = empty_dir(&d);
        chmod(&d, 0o755);
        assert_eq!(r, Ok(0));
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod read_only_config_tests {
    use super::config_writable_by_me;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_configuration_this_user_can_write_is_named() {
        let d = std::env::temp_dir().join(format!("lf-rocfg-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let f = d.join("leanfast.json");
        fs::write(&f, "{}").unwrap();
        let why = config_writable_by_me(&f).unwrap();
        assert!(why.contains("leanfast.json"), "{why}");
        // a read-only file in a read-only directory: refused only where this user can still write a
        // directory above it (or is root, who can write anything)
        fs::set_permissions(&f, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        let r = config_writable_by_me(&f);
        // SAFETY: plain system call.
        if unsafe { libc::geteuid() } == 0 {
            assert!(r.is_some());
        } else if let Some(why) = &r {
            assert!(!why.contains("leanfast.json can be written"), "{why}");
        }
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&d);
    }
}
