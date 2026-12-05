//! The C shim (shim/lf_shim.c). Nothing else in the crate calls into Lean.
use std::os::raw::{c_int, c_uint, c_void};

#[repr(C)]
pub struct LeanObject {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct ShimResult {
    pub out: *mut LeanObject,
    pub stats: *mut LeanObject,
    pub code: u32,
    pub fallback: u8,
}

/// `lf_shim_check` flags.
pub const CHECK_HAS_LEAN_PATH: u8 = 1;
pub const CHECK_HEADER_ONLY: u8 = 2;
/// `Leanfast.Engine.checkIsolated`: a fresh import, Lean's own command loop, nothing shared or kept.
pub const CHECK_ISOLATED: u8 = 4;

pub type GuardedFn = unsafe extern "C-unwind" fn(*mut c_void);

extern "C-unwind" {
    pub fn lf_shim_start(
        sysroot: *const u8,
        sysroot_len: usize,
        task_workers: c_uint,
        thread_stack_bytes: usize,
        err: *mut *mut LeanObject,
    ) -> c_int;
    pub fn lf_shim_thread_enter();
    pub fn lf_shim_thread_exit();
    pub fn lf_shim_engine_new(
        store: *const u8,
        store_len: usize,
        err: *mut *mut LeanObject,
    ) -> *mut LeanObject;
    pub fn lf_shim_cancel_new() -> *mut LeanObject;
    pub fn lf_shim_cancel_set(tk: *mut LeanObject);
    pub fn lf_shim_cancel_is_set(tk: *mut LeanObject) -> u8;
    pub fn lf_shim_check(
        engine: *mut LeanObject,
        file: *const u8,
        file_len: usize,
        contents: *const u8,
        contents_len: usize,
        main_mod: *const u8,
        main_mod_len: usize,
        lean_path: *const u8,
        lean_path_len: usize,
        options: *const u8,
        options_len: usize,
        flags: u8,
        cancel_tk: *mut LeanObject,
        res: *mut ShimResult,
    );
    pub fn lf_shim_main_module(file: *const u8, file_len: usize, cwd: *const u8, cwd_len: usize) -> *mut LeanObject;
    pub fn lf_shim_capture_stdio(out_fd: *mut c_int, in_fd: *mut c_int) -> c_int;
    pub fn lf_host_stdout_leaked() -> u64;
    pub fn lf_shim_probe(engine: *mut LeanObject);
    /// Async-signal-safe; 0 when the runtime has no stop window (stock dynamic runtime).
    pub fn lf_shim_stop_unsafe(pc: usize) -> c_int;
    /// The bounds of section lean_text (0, 0 in a dynamic link).
    pub fn lf_shim_lean_text(start: *mut usize, end: *mut usize);
    pub fn lf_shim_test_stall();
    pub fn lf_shim_release_memory(engine: *mut LeanObject) -> u64;
    pub fn lf_shim_collect_thread();
    pub fn lf_shim_check_memory(engine: *mut LeanObject, cancel_tk: *mut LeanObject) -> u64;
    pub fn lf_shim_forget_check(engine: *mut LeanObject, cancel_tk: *mut LeanObject);
    pub fn lf_shim_memory_now() -> u64;
    pub fn lf_shim_engine_status(engine: *mut LeanObject) -> *mut LeanObject;
    pub fn lf_shim_release_report(engine: *mut LeanObject) -> *mut LeanObject;
    /// Consumes `stats` and `header`.
    pub fn lf_shim_merge_stats(stats: *mut LeanObject, header: *mut LeanObject, header_ms: u64, lock_wait_ms: u64) -> *mut LeanObject;
    pub fn lf_shim_bytes(byte_array: *mut LeanObject, len: *mut usize) -> *const u8;
    pub fn lf_shim_str(s: *mut LeanObject, len: *mut usize) -> *const u8;
    pub fn lf_shim_inc(o: *mut LeanObject);
    pub fn lf_shim_dec(o: *mut LeanObject);
    /// Runs `f(arg)`; returns 0 when it returned, 1 when `lf_shim_escape(buf)` was called under it.
    pub fn lf_shim_run_guarded(buf: *mut c_void, f: GuardedFn, arg: *mut c_void) -> c_int;
    pub fn lf_shim_escape(buf: *mut c_void) -> !;
}

/// An owned reference to a Lean object that has been marked multi-threaded.
pub struct LeanRef(pub *mut LeanObject);

unsafe impl Send for LeanRef {}
unsafe impl Sync for LeanRef {}

impl LeanRef {
    pub fn ptr(&self) -> *mut LeanObject {
        self.0
    }
}

impl Clone for LeanRef {
    fn clone(&self) -> Self {
        unsafe { lf_shim_inc(self.0) };
        LeanRef(self.0)
    }
}

impl Drop for LeanRef {
    fn drop(&mut self) {
        unsafe { lf_shim_dec(self.0) }
    }
}

/// Copies a Lean `String` out and releases it.
pub unsafe fn take_string(s: *mut LeanObject) -> String {
    let mut len = 0usize;
    let p = lf_shim_str(s, &mut len);
    let out = String::from_utf8_lossy(std::slice::from_raw_parts(p, len)).into_owned();
    lf_shim_dec(s);
    out
}

/// Copies a Lean `ByteArray` out and releases it.
pub unsafe fn take_bytes(b: *mut LeanObject) -> Vec<u8> {
    let mut len = 0usize;
    let p = lf_shim_bytes(b, &mut len);
    let out = std::slice::from_raw_parts(p, len).to_vec();
    lf_shim_dec(b);
    out
}
