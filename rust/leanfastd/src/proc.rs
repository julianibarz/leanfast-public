//! Running a child process to completion while watching a cancel flag and a deadline.

use lf_core::CancelToken;
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct Finished {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: ExitStatus,
    /// The child was killed because of the cancel flag or the deadline.
    pub killed: bool,
}

/// How often the cancel flag and the deadline are looked at while the child is silent.
const POLL_MS: libc::c_int = 50;

/// Spawns `cmd` with stdin closed and collects stdout and stderr until it exits.
pub fn run(cmd: &mut Command, cancel: Option<&CancelToken>, deadline: Option<Instant>) -> io::Result<Finished> {
    run_watched(cmd, cancel, deadline, &mut |_| {})
}

/// As [`run`]; `started` is told the child's process id as soon as it exists.
pub fn run_watched(
    cmd: &mut Command,
    cancel: Option<&CancelToken>,
    deadline: Option<Instant>,
    started: &mut dyn FnMut(u32),
) -> io::Result<Finished> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    started(child.id());
    let r = pump(&mut child, cancel, deadline);
    if r.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    r
}

fn pump(child: &mut Child, cancel: Option<&CancelToken>, deadline: Option<Instant>) -> io::Result<Finished> {
    let mut out = child.stdout.take().expect("stdout is piped");
    let mut err = child.stderr.take().expect("stderr is piped");
    let fds = [out.as_raw_fd(), err.as_raw_fd()];
    let mut open = [true, true];
    let mut bufs = [Vec::new(), Vec::new()];
    let mut chunk = vec![0u8; 64 * 1024];
    let mut killed_at: Option<Instant> = None;
    let must_stop = |now: Instant| cancel.is_some_and(|c| c.is_cancelled()) || deadline.is_some_and(|d| now >= d);

    while open[0] || open[1] {
        let now = Instant::now();
        match killed_at {
            None if must_stop(now) => {
                let _ = child.kill();
                killed_at = Some(now);
            }
            // Something else may hold the pipes open after the kill; do not wait for it.
            Some(t) if now.duration_since(t) > Duration::from_secs(2) => break,
            _ => {}
        }
        let mut pfd = [
            libc::pollfd { fd: if open[0] { fds[0] } else { -1 }, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if open[1] { fds[1] } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: `pfd` is a valid array of two entries; the descriptors are owned by `out` and `err`.
        let rc = unsafe { libc::poll(pfd.as_mut_ptr(), 2 as libc::nfds_t, POLL_MS) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for i in 0..2 {
            if open[i] && pfd[i].revents != 0 {
                let r = if i == 0 { out.read(&mut chunk) } else { err.read(&mut chunk) };
                match r {
                    Ok(0) => open[i] = false,
                    Ok(n) => bufs[i].extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => open[i] = false,
                }
            }
        }
    }
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if killed_at.is_none() && must_stop(Instant::now()) {
            let _ = child.kill();
            killed_at = Some(Instant::now());
        }
        thread::sleep(Duration::from_micros(200));
    };
    let [stdout, stderr] = bufs;
    Ok(Finished { stdout, stderr, status, killed: killed_at.is_some() })
}

/// Removes every `LEAN*` variable the server itself runs with and sets the client's instead.
pub fn apply_client_env(cmd: &mut Command, env: &[(String, String)]) {
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("LEAN") {
            cmd.env_remove(k);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
}
