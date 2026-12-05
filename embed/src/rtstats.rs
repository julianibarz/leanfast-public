//! Counters of a patched Lean runtime (embed/runtime): with `LEANFAST_TASK_STATS=1`, the task
//! manager counts task and promise frees by kind and its notifies and wake-ups. The runtime prints
//! them at `exit`, which a server never reaches (it ends with `_exit`), so they are read here, for
//! `status` and for one stderr line when the process ends through `lf_core::platform::exit_now`.

use std::sync::OnceLock;

type StatsFn = unsafe extern "C" fn(*mut u64, usize) -> usize;
type NamesFn = unsafe extern "C" fn(*mut usize) -> *const *const std::ffi::c_char;
type EnabledFn = unsafe extern "C" fn() -> u8;

struct Api {
    stats: StatsFn,
    names: Vec<String>,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let stats = libc::dlsym(libc::RTLD_DEFAULT, c"lean_task_free_stats".as_ptr());
        let names = libc::dlsym(libc::RTLD_DEFAULT, c"lean_task_free_stats_names".as_ptr());
        let enabled = libc::dlsym(libc::RTLD_DEFAULT, c"lean_task_free_stats_enabled".as_ptr());
        if stats.is_null() || names.is_null() || enabled.is_null() {
            return None;
        }
        let enabled: EnabledFn = std::mem::transmute(enabled);
        if enabled() == 0 {
            return None;
        }
        let names: NamesFn = std::mem::transmute(names);
        let mut n = 0usize;
        let p = names(&mut n);
        let names = (0..n)
            .map(|i| std::ffi::CStr::from_ptr(*p.add(i)).to_string_lossy().into_owned())
            .collect();
        Some(Api { stats: std::mem::transmute(stats), names })
    })
    .as_ref()
}

/// The counters by name, or `None` when the runtime has none or `LEANFAST_TASK_STATS` was not 1.
pub fn counters() -> Option<Vec<(&'static str, u64)>> {
    let a = api()?;
    let mut v = vec![0u64; a.names.len()];
    // SAFETY: the runtime writes at most `v.len()` counters.
    unsafe { (a.stats)(v.as_mut_ptr(), v.len()) };
    Some(a.names.iter().map(String::as_str).zip(v).collect())
}

/// `{"finished_st":..,...}`, or `None` as for `counters`.
pub fn json() -> Option<String> {
    let c = counters()?;
    let fields: Vec<String> = c.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
    Some(format!("{{{}}}", fields.join(",")))
}

fn write_line() {
    if let Some(c) = counters() {
        let fields: Vec<String> = c.iter().map(|(k, v)| format!(" {k}={v}")).collect();
        lf_core::platform::write_stderr(&format!("leanfast task stats:{}\n", fields.join("")));
    }
}

/// After the runtime started: the stderr line at `exit_now`, if the runtime counts.
pub fn install() {
    if api().is_some() {
        lf_core::platform::set_exit_now_hook(write_line);
    }
}
