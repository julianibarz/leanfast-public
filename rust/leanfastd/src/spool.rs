//! The file transport, for clients whose sandbox forbids Unix sockets.
//!
//! Layout of the spool directory:
//! - `req/NAME.req`: a request frame, written by the client as `NAME.tmp` and renamed;
//! - `rep/NAME.rep`: the final response frame for request NAME, written the same way by the server
//!   (for a verdict in parts, `proto::Response::Chunk`, its frames one after the other);
//! - `rep/NAME.run`: empty, written by the server when the check of request NAME starts, for a client
//!   that asked (`proto::BEATS_ENV`): an end of the server from then on is one the request may have
//!   caused. The client removes it;
//! - `alive`: rewritten by the server twice a second while its scheduler is healthy; a client that
//!   sees it older than its stall time treats the server as gone and sends its request again. It holds
//!   the server's process id and start time (`PID START_MS`): another text is another server, which
//!   emptied `req/` when it started, so the client sends its request again.
//!
//! The server polls `req/`. Request names start with the client's process id (`PID-...`); the server
//! treats the client as gone, and cancels its check, when that process no longer exists.

use crate::server::{handle_payload, read_small, Conn, Peer, Shared};
use lf_core::platform;
use lf_core::proto;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const ALIVE_EVERY: Duration = Duration::from_millis(500);
const SWEEP_EVERY: Duration = Duration::from_secs(30);
/// Replies nobody collected and half-written requests older than this are removed.
const STALE_MS: u64 = 10 * 60 * 1000;

/// Makes the spool ready for this server and returns what it writes into `alive`: its process id and
/// when it started, so that a client can tell the next server from this one even when it has the same
/// process id (a container that restarts it, or servers in one test process).
pub fn prepare(spool: &Path) -> io::Result<String> {
    fs::create_dir_all(spool.join("req"))?;
    fs::create_dir_all(spool.join("rep"))?;
    // Requests left from an earlier server were answered by nobody; their clients have fallen back.
    for dir in ["req", "rep"] {
        for e in fs::read_dir(spool.join(dir))?.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
    let alive = format!("{} {}", std::process::id(), platform::now_ms());
    write_alive(&spool.join("alive"), &alive)?;
    Ok(alive)
}

/// Writes `alive` whole: a client that reads it as `fs::write` truncates it would find it empty and
/// take that for another server (a server end of its request).
fn write_alive(path: &Path, text: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

struct SpoolPeer {
    rep_dir: PathBuf,
    name: String,
    /// The client's process id, if the request name carries one.
    pid: Option<i32>,
    /// `rep/NAME.run` is written.
    told_running: bool,
}

impl Peer for SpoolPeer {
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        let tmp = self.rep_dir.join(format!("{}.tmp", self.name));
        fs::write(&tmp, frame)?;
        fs::rename(&tmp, self.rep_dir.join(format!("{}.rep", self.name)))
    }

    fn alive(&mut self) -> bool {
        self.pid.is_none_or(platform::process_exists)
    }

    fn heartbeat(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// The frames one after the other in the one reply file, written from the output as they go.
    fn send_verdict(&mut self, exit_code: i32, stdout: &[u8], chunked: bool, chunk: usize) -> io::Result<()> {
        let tmp = self.rep_dir.join(format!("{}.tmp", self.name));
        let written = (|| {
            let mut f = io::BufWriter::with_capacity(1 << 20, fs::File::create(&tmp)?);
            proto::write_verdict(&mut f, exit_code, stdout, chunked, chunk)?;
            f.into_inner().map_err(|e| e.into_error())?;
            fs::rename(&tmp, self.rep_dir.join(format!("{}.rep", self.name)))
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }

    /// `rep/NAME.run`, once: the client removes it with the answer.
    fn running(&mut self) -> io::Result<()> {
        if !self.told_running {
            fs::write(self.rep_dir.join(format!("{}.run", self.name)), b"")?;
            self.told_running = true;
        }
        Ok(())
    }

    fn transport(&self) -> &'static str {
        "spool"
    }
}

fn sweep(dir: &Path, now_ms: u64) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if let Ok(meta) = e.metadata() {
            if now_ms.saturating_sub(platform::mtime_ms(&meta)) > STALE_MS {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

pub(crate) fn spool_main(shared: Arc<Shared>) {
    let Some(spool) = shared.cfg.spool.clone() else { return };
    let req_dir = spool.join("req");
    let rep_dir = spool.join("rep");
    let alive = spool.join("alive");
    let mut last_alive = Instant::now();
    let mut last_sweep = Instant::now();
    let mut last_request = Instant::now() - Duration::from_secs(60);
    while !shared.stopping.load(SeqCst) {
        if let Ok(rd) = fs::read_dir(&req_dir) {
            for e in rd.flatten() {
                let file_name = e.file_name();
                let Some(name) = file_name.to_str().and_then(|n| n.strip_suffix(".req")) else { continue };
                let t0 = Instant::now();
                let path = e.path();
                let bytes = read_small(&path, proto::MAX_FRAME as u64 + 8);
                let _ = fs::remove_file(&path);
                let Ok(bytes) = bytes else { continue };
                last_request = t0;
                let pid = name.split('-').next().and_then(|p| p.parse::<i32>().ok());
                let mut peer = SpoolPeer { rep_dir: rep_dir.clone(), name: name.to_string(), pid, told_running: false };
                let s = shared.clone();
                let conn = Conn::new(&shared);
                let _ = thread::Builder::new().name("lf-spool-req".into()).stack_size(256 * 1024).spawn(move || {
                    let _conn = conn;
                    match proto::unframe(&bytes, proto::REQUEST_MAGIC) {
                        Ok(payload) => handle_payload(&s, payload, &mut peer, t0),
                        Err(e) => {
                            let _ = peer.send(&proto::Response::Error(e.to_string()).encode());
                        }
                    }
                });
            }
        }
        let now = Instant::now();
        if now.duration_since(last_alive) >= ALIVE_EVERY && shared.scheduler_alive() {
            last_alive = now;
            let _ = write_alive(&alive, &shared.spool_alive);
        }
        if now.duration_since(last_sweep) >= SWEEP_EVERY {
            last_sweep = now;
            let now_ms = platform::now_ms();
            sweep(&req_dir, now_ms);
            sweep(&rep_dir, now_ms);
        }
        // Poll quickly while requests keep coming, lazily when idle.
        let busy = now.duration_since(last_request) < Duration::from_secs(2);
        thread::sleep(Duration::from_millis(if busy { 1 } else { 10 }));
    }
    let _ = fs::remove_file(&alive);
}
