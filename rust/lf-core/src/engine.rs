//! The contract between the server and a check engine.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::SeqCst};
use std::sync::Arc;

/// One check, as the client sent it.
///
/// Fields may be added over time; build values with `..Default::default()` to stay source compatible.
#[derive(Clone, Debug, Default)]
pub struct CheckRequest {
    /// Server-wide unique id of this check (the id `status` shows and `cancel ID` takes).
    pub id: u64,
    /// Exactly as given on the command line; it appears in messages.
    pub file_name: String,
    /// The file's bytes as the client read them.
    pub contents: Vec<u8>,
    /// The main module name stock Lean derives for this file (`moduleNameOfFileName` with the working
    /// directory as root), computed by the client. `None`: the file is outside the working directory and
    /// stock uses `_stdin`. Components are joined with '.'; a component that is not `[A-Za-z_][A-Za-z0-9_]*`
    /// is wrapped in «», as Lean prints names (directories such as `.oma` do occur). Use
    /// [`CheckRequest::main_module_components`] for the exact components.
    pub main_module: Option<String>,
    /// The client's working directory (absolute).
    pub cwd: String,
    /// The client's `LEAN*` environment variables (`LEAN_PATH`, `LEAN_SYSROOT`, ...), sorted by name.
    /// `LEAN_PATH` differs from check to check. An engine that cannot honour a variable must decline.
    pub env: Vec<(String, String)>,
    /// `-D` options of the command line, each `NAME=VALUE`, in command-line order (stock Lean's
    /// `lean -D NAME=VALUE FILE`). Part of the request's identity through its arguments.
    pub options: Vec<String>,
}

impl CheckRequest {
    /// The components of `main_module`, unescaped: `Some(["Foo", "Bar"])` for `Foo.Bar`,
    /// `Some([".oma", "x"])` for `«.oma».x`, `None` for `_stdin`.
    pub fn main_module_components(&self) -> Option<Vec<String>> {
        self.main_module.as_deref().map(split_module_name)
    }

    pub fn env_var(&self, name: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The file's absolute path: `file_name` resolved against `cwd` (symbolic links are not resolved).
    pub fn abs_path(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.cwd).join(&self.file_name)
    }
}

/// Joins module name components into the textual form used in `CheckRequest::main_module`.
/// Returns `None` when a component cannot be written (it contains '»').
pub fn join_module_name<S: AsRef<str>>(components: &[S]) -> Option<String> {
    let mut out = String::new();
    for (i, c) in components.iter().enumerate() {
        let c = c.as_ref();
        if c.contains('»') {
            return None;
        }
        if i > 0 {
            out.push('.');
        }
        let plain = !c.is_empty()
            && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !c.as_bytes()[0].is_ascii_digit();
        if plain {
            out.push_str(c);
        } else {
            out.push('«');
            out.push_str(c);
            out.push('»');
        }
    }
    Some(out)
}

/// Inverse of [`join_module_name`].
pub fn split_module_name(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for ch in s.chars() {
        match ch {
            '«' if !quoted => {
                quoted = true;
                any = true;
            }
            '»' if quoted => quoted = false,
            '.' if !quoted => {
                out.push(std::mem::take(&mut cur));
                any = false;
            }
            _ => {
                cur.push(ch);
                any = true;
            }
        }
    }
    if any || !out.is_empty() {
        out.push(cur);
    }
    out
}

/// An engine's answer.
#[derive(Clone, Debug, Default)]
pub struct CheckResponse {
    /// What stock `lean FILE` would have written to stdout.
    pub stdout: Vec<u8>,
    /// What stock `lean FILE` would have exited with.
    pub exit_code: i32,
    /// A JSON value (normally an object) with the engine's own figures; copied into the verdict log.
    /// Empty means none.
    pub stats_json: String,
    /// The engine declines. `stdout` and `exit_code` are ignored. The server runs the check once more,
    /// isolated (`Engine::check_isolated`); a second decline is answered as an internal error.
    pub fallback: bool,
}

impl CheckResponse {
    pub fn verdict(stdout: Vec<u8>, exit_code: i32) -> Self {
        CheckResponse { stdout, exit_code, stats_json: String::new(), fallback: false }
    }

    /// A decline; `reason` ends up in the verdict log.
    pub fn decline(reason: &str) -> Self {
        let stats_json = format!("{{\"declined\":{}}}", crate::json::quote(reason));
        CheckResponse { stdout: Vec::new(), exit_code: 0, stats_json, fallback: true }
    }
}

/// A check engine. One instance serves all checks; `check` is called concurrently from the server's
/// check threads (as many as the configured concurrency).
pub trait Engine: Send + Sync + 'static {
    /// Runs one check to completion. Must return promptly once `cancel` is set; what it returns then is
    /// discarded. A panic is caught by the server, which treats it as a decline.
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse;

    /// The second and last try of a check on which `check` declined or panicked. An engine that can
    /// run a check apart from what its other checks share (a fresh environment, a process of its own)
    /// does so here. The default is an ordinary second run.
    fn check_isolated(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.check(req, cancel)
    }

    /// Second rung of the kill ladder. Called from the scheduler thread when check `id` was cancelled and
    /// `check` has still not returned after the configured grace period. The request has already been
    /// answered and the server no longer waits for that `check` call: its thread is counted as lost and
    /// replaced. An engine that is able to stop the work may do so here. Must not block.
    fn kill(&self, _id: u64) {}

    /// Identifies by content everything this request can import, so that the whole-file result cache
    /// can be used although `LEAN_PATH` is a different string for every check.
    ///
    /// `Some(fp)`: the cache key is the file's bytes, its name as given, the main module, the `LEAN*`
    /// environment without `LEAN_PATH`, the configured toolchain and generation ids, the engine id, and
    /// `fp`. Neither the text of `LEAN_PATH` nor the working directory is in the key, so `fp` stands for
    /// all that the search path contributes. `None` (the default): the server uses the cache only when
    /// every `LEAN_PATH` root is a configured static root, and passes every other check to the engine.
    ///
    /// The rule: equal fingerprints must imply that every module name resolves to files with the same
    /// bytes in both requests. A fingerprint that distinguishes more than necessary only costs hits.
    /// One way to meet it, with the roots of `LEAN_PATH` taken in order and relative ones resolved
    /// against `req.cwd`:
    /// - a static root (the toolchain's library, a package build directory: what the server's
    ///   `static_roots` setting matches) contributes its position and its absolute path; its files are
    ///   covered by the generation id and are not read;
    /// - any other root (an overlay directory, a project's own build directory) contributes its
    ///   position and, for every file under it that an import can read (`*.olean*`), the path
    ///   relative to the root and a hash of the content. The root's own path is left out: two overlay
    ///   directories with the same files are the same dependency. Hashing all of the root is the
    ///   simple form; only the modules in the file's import closure is the exact one;
    /// - `None` whenever that cannot be established, for example for a root that cannot be read.
    ///
    /// Two things the server sees to itself. A result whose output contains the text of a `LEAN_PATH`
    /// entry is not stored (the message for an import that is not found prints the search path, which
    /// the key does not hold). And after a check whose key holds a fingerprint the server asks for the
    /// fingerprint again, on the check's thread, and stores the result only if it is unchanged: files
    /// under the search path may change while a check runs.
    ///
    /// Called on a request thread before the cache is consulted, concurrently, with `req.id == 0`. It is
    /// on the path of every cache hit, so it should cost little in the common case: remember content
    /// hashes by (device, inode, size, modification time), so that a repeat is one directory listing
    /// and one `stat` per file. It must not wait for a lock that a check thread can hold. The warm-up
    /// calls it too, for every header it replays.
    /// `lf_core::roots` does all of this for an engine that reads imports as stock Lean does.
    fn dependency_fingerprint(&self, _req: &CheckRequest) -> Option<String> {
        None
    }

    /// Live bytes attributable to check `id`, if the engine can tell (for example from a per-check
    /// allocator heap). With figures for every running check the memory watchdog cancels the largest
    /// check; without, the one that has been running longest. Called on the scheduler thread; must not
    /// block.
    fn check_memory(&self, _id: u64) -> Option<u64> {
        None
    }

    /// Bytes held outside the server process on this engine's behalf (its child processes, busy or
    /// idle). The memory watchdog adds them to the server's own footprint. Called on the scheduler
    /// thread; must not block.
    fn external_memory(&self) -> u64 {
        0
    }

    /// The server is above a memory limit: give back whatever can be recomputed (cached states, idle
    /// child processes). Called from the scheduler thread, at most once per `shed_cooldown_ms` while
    /// the condition lasts; must not block, so real work belongs on a thread of the engine's own.
    fn release_memory(&self) {}

    /// Whether a `release_memory` asked for has not finished yet: what it frees is still being freed,
    /// so the footprint does not show it. Called on the scheduler thread; must not block.
    fn releasing(&self) -> bool {
        false
    }

    /// The machine reports a disk warning (`true`) or its end (`false`). While paused the engine should
    /// add nothing to its own store. Called on the scheduler thread; must not block.
    fn pause_store_writes(&self, _paused: bool) {}

    /// The engine's own figures for `status`, as a JSON object (for example threads it stopped by force
    /// or gave up on). Called on the scheduler thread; must not block.
    fn status_json(&self) -> Option<String> {
        None
    }

    /// Writes to the store what the engine keeps across restarts and has changed since it last
    /// wrote it (`lf_core::roots`: the remembered content hashes). Called on the server's writer
    /// thread only: at most every 2 s while there is work, and when the server stops. Must not wait
    /// for a check thread.
    fn save_state(&self) -> Result<(), String> {
        Ok(())
    }

    /// The age of the oldest header pass (import) in progress, if the engine runs them apart and one
    /// is. A check that waits for another check's import uses no processor time and is not stalled.
    /// Called on the scheduler thread; must not block.
    fn header_pass_age(&self) -> Option<std::time::Duration> {
        None
    }
}

type Callback = Box<dyn FnOnce() + Send + 'static>;

/// Marks a callback that has been taken for invocation. Misaligned, so never a valid `Box` address.
#[allow(clippy::manual_dangling_ptr)]
const TAKEN: *mut Callback = 1 as *mut Callback;

struct CancelInner {
    flag: AtomicBool,
    callback: AtomicPtr<Callback>,
}

/// Cooperative cancellation: an atomic flag plus one optional callback. Cloneable, lock-free.
#[derive(Clone)]
pub struct CancelToken(Arc<CancelInner>);

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        CancelToken(Arc::new(CancelInner { flag: AtomicBool::new(false), callback: AtomicPtr::new(ptr::null_mut()) }))
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(SeqCst)
    }

    /// Sets the flag and invokes the registered callback (at most once over the token's life), on the
    /// calling thread. Returns true if this call was the one that set the flag.
    pub fn cancel(&self) -> bool {
        let first = !self.0.flag.swap(true, SeqCst);
        self.0.fire();
        first
    }

    /// Registers the callback that `cancel()` invokes, for example to forward the cancel to Lean's own
    /// token. Only the first registration counts (returns false otherwise). If the token is already
    /// cancelled the callback runs immediately on the calling thread. The callback runs on whichever
    /// thread cancels (normally the server's scheduler thread), so it must be short and must not block.
    pub fn on_cancel<F: FnOnce() + Send + 'static>(&self, f: F) -> bool {
        let p = Box::into_raw(Box::new(Box::new(f) as Callback));
        if self.0.callback.compare_exchange(ptr::null_mut(), p, SeqCst, SeqCst).is_err() {
            // SAFETY: `p` came from `Box::into_raw` above and was never published.
            drop(unsafe { Box::from_raw(p) });
            return false;
        }
        // `cancel` stores the flag and then loads the callback; we stored the callback and now load the
        // flag. With SeqCst at least one side sees the other, and the exchange in `fire` makes it run once.
        if self.0.flag.load(SeqCst) {
            self.0.fire();
        }
        true
    }
}

impl CancelInner {
    fn fire(&self) {
        let p = self.callback.load(SeqCst);
        if p.is_null() || p == TAKEN {
            return;
        }
        if self.callback.compare_exchange(p, TAKEN, SeqCst, SeqCst).is_ok() {
            // SAFETY: the exchange succeeded, so this thread is the only one that owns `p`.
            let f = unsafe { Box::from_raw(p) };
            let _ = catch_unwind(AssertUnwindSafe(*f));
        }
    }
}

impl Drop for CancelInner {
    fn drop(&mut self) {
        let p = *self.callback.get_mut();
        if !p.is_null() && p != TAKEN {
            // SAFETY: registered and never taken; we hold the last reference.
            drop(unsafe { Box::from_raw(p) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn callback_runs_once_in_either_order() {
        let n = Arc::new(AtomicUsize::new(0));
        let t = CancelToken::new();
        let n1 = n.clone();
        assert!(t.on_cancel(move || {
            n1.fetch_add(1, SeqCst);
        }));
        assert!(!t.on_cancel(|| {}));
        assert!(!t.is_cancelled());
        assert!(t.cancel());
        assert!(!t.cancel());
        assert_eq!(n.load(SeqCst), 1);

        let t = CancelToken::new();
        t.cancel();
        let n2 = n.clone();
        t.on_cancel(move || {
            n2.fetch_add(1, SeqCst);
        });
        assert_eq!(n.load(SeqCst), 2);
    }

    #[test]
    fn racing_cancel_and_register() {
        for _ in 0..2000 {
            let n = Arc::new(AtomicUsize::new(0));
            let t = CancelToken::new();
            let (t2, n2) = (t.clone(), n.clone());
            let h = std::thread::spawn(move || {
                t2.on_cancel(move || {
                    n2.fetch_add(1, SeqCst);
                });
            });
            t.cancel();
            h.join().unwrap();
            assert_eq!(n.load(SeqCst), 1);
        }
    }

    #[test]
    fn unregistered_callback_is_freed() {
        let n = Arc::new(());
        let t = CancelToken::new();
        let n2 = n.clone();
        t.on_cancel(move || drop(n2));
        drop(t);
        assert_eq!(Arc::strong_count(&n), 1);
    }

    #[test]
    fn module_names() {
        assert_eq!(join_module_name(&["Foo", "Bar"]).unwrap(), "Foo.Bar");
        assert_eq!(join_module_name(&[".oma", "a-1", "x"]).unwrap(), "«.oma».«a-1».x");
        for parts in [vec!["Foo", "Bar"], vec![".oma", "a.b", "x"], vec!["x"], vec!["", "y"], vec!["9a"]] {
            let s = join_module_name(&parts).unwrap();
            assert_eq!(split_module_name(&s), parts, "{s}");
        }
        assert!(join_module_name(&["a»b"]).is_none());
    }
}
