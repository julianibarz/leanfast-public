//! Starting Lean's runtime inside this process. Once, never undone.
use crate::sys;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Lean's own default for 64-bit targets (src/runtime/thread.cpp, LEAN_DEFAULT_THREAD_STACK_SIZE).
/// Address space only: pages are committed when touched.
pub const DEFAULT_THREAD_STACK: usize = 1 << 30;
/// LEAN_STACK_BUFFER_SPACE: what Lean adds to the configured size when it creates a thread.
pub const STACK_BUFFER: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Toolchain root; its `lib/lean` goes on the search path after `LEAN_PATH`.
    pub sysroot: PathBuf,
    /// Size of Lean's task pool, shared by all checks. 0 runs every task inline (no pool).
    pub task_workers: u32,
    /// Stack of every thread that runs Lean code: Lean's pool threads and our check threads.
    pub thread_stack: usize,
    /// Point fd 1 at a counting sink and fd 0 at /dev/null (see `Runtime::host_stdout`). Without
    /// it, output a checked file writes from a pool thread goes to the host's stdout unnoticed.
    pub capture_stdio: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let sysroot = std::env::var_os("LEAN_SYSROOT")
            .or_else(|| std::env::var_os("LEANFAST_SYSROOT"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("LF_DEFAULT_SYSROOT")));
        // same rules as the `lean` binary: LEAN_NUM_THREADS, LEAN_STACK_SIZE_KB
        let task_workers = std::env::var("LEAN_NUM_THREADS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
            });
        let thread_stack = std::env::var("LEAN_STACK_SIZE_KB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|kb| kb / 4 * 4 * 1024)
            .filter(|&b| b > 0)
            .unwrap_or(DEFAULT_THREAD_STACK);
        RuntimeConfig { sysroot, task_workers, thread_stack, capture_stdio: true }
    }
}

#[derive(Debug)]
pub struct Runtime {
    pub config: RuntimeConfig,
    /// The descriptors that were fd 1 and fd 0 before the capture.
    pub host_stdout: Option<i32>,
    pub host_stdin: Option<i32>,
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

/// Starts the runtime on first call; later calls return the first outcome and ignore `config`.
pub fn start(config: RuntimeConfig) -> Result<&'static Runtime, String> {
    RUNTIME
        .get_or_init(|| {
            let cfg = config.clone();
            // The engine's import code (Leanfast.Image) takes the toolchain root from this variable
            // and otherwise runs `lean --print-prefix`. No other thread of ours exists yet.
            if std::env::var_os("LEANFAST_SYSROOT").is_none() {
                unsafe { std::env::set_var("LEANFAST_SYSROOT", &cfg.sysroot) };
            }
            let (mut out, mut inp) = (-1, -1);
            if cfg.capture_stdio && unsafe { sys::lf_shim_capture_stdio(&mut out, &mut inp) } == 0 {
                return Err("cannot redirect the standard streams".to_string());
            }
            let (tx, rx) = std::sync::mpsc::channel();
            // Initialisation runs Lean code, so it gets a Lean-sized stack like everything else.
            // The thread then stays parked for the life of the process, as the main thread of
            // `lean` does: its thread-local runtime state and allocator heap are never torn down.
            std::thread::Builder::new()
                .name("lean-init".into())
                .stack_size(cfg.thread_stack + STACK_BUFFER)
                .spawn(move || {
                    let _ = tx.send(unsafe { start_on_this_thread(&cfg) });
                    loop {
                        std::thread::park();
                    }
                })
                .map_err(|e| format!("cannot spawn the initialisation thread: {e}"))?;
            rx.recv().map_err(|_| "Lean initialisation died".to_string())??;
            Ok(Runtime { config, host_stdout: (out >= 0).then_some(out), host_stdin: (inp >= 0).then_some(inp) })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

pub fn get() -> Option<&'static Runtime> {
    RUNTIME.get().and_then(|r| r.as_ref().ok())
}

unsafe fn start_on_this_thread(cfg: &RuntimeConfig) -> Result<(), String> {
    let sysroot = cfg.sysroot.to_string_lossy().into_owned();
    let mut err: *mut sys::LeanObject = std::ptr::null_mut();
    crate::threadmem::install();
    let step = sys::lf_shim_start(
        sysroot.as_ptr(),
        sysroot.len(),
        cfg.task_workers,
        cfg.thread_stack,
        &mut err,
    );
    if step != 0 {
        let what = ["", "module initialisation", "search path"][step as usize];
        return Err(format!("Lean start-up failed at {what}: {}", sys::take_string(err)));
    }
    crate::rtstats::install();
    Ok(())
}
