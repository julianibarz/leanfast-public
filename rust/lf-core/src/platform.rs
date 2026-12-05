//! The operating-system specific parts: memory footprint, free disk space, wall clock.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The machine's physical memory in bytes; 0 if it cannot be read.
pub fn physical_memory_bytes() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    if pages > 0 && size > 0 { (pages as u64).saturating_mul(size as u64) } else { 0 }
}

/// The server's own memory footprint in bytes, as the machine's memory watchdog would count it.
pub fn footprint_bytes() -> Option<u64> {
    process_footprint_bytes(std::process::id())
}

/// The memory footprint of process `pid` (our own, or a child's).
///
/// macOS: `ri_phys_footprint` (what Activity Monitor and jetsam use).
#[cfg(target_os = "macos")]
pub fn process_footprint_bytes(pid: u32) -> Option<u64> {
    // SAFETY: `proc_pid_rusage` fills the struct we pass; the flavor matches the struct.
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let rc = libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
        );
        if rc == 0 {
            Some(info.ri_phys_footprint)
        } else {
            None
        }
    }
}

/// Linux: anonymous and shared-memory resident pages plus swap. Clean file-backed pages (a mapped
/// image) are left out, as `phys_footprint` leaves them out.
#[cfg(target_os = "linux")]
pub fn process_footprint_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_proc_status(&status)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn process_footprint_bytes(_pid: u32) -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status(status: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let line = status.lines().find(|l| l.starts_with(name))?;
        line[name.len()..].split_whitespace().next()?.parse::<u64>().ok()
    };
    let anon = field("RssAnon:");
    let total = match anon {
        Some(a) => a + field("RssShmem:").unwrap_or(0),
        // Kernels before 4.5 only report the sum.
        None => field("VmRSS:")?,
    };
    Some((total + field("VmSwap:").unwrap_or(0)) * 1024)
}

/// Bytes an unprivileged process may still write on the volume holding `path`.
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid C string and `st` is a properly sized out-parameter.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
}

/// Writes to the process's stderr without taking the standard library's stderr lock, so a thread that
/// dies while logging cannot block anyone else's diagnostics.
pub fn write_stderr(text: &str) {
    crate::bugs::remember_log(text);
    let mut b = text.as_bytes();
    while !b.is_empty() {
        // SAFETY: `b` is a valid buffer of the given length.
        let n = unsafe { libc::write(2, b.as_ptr() as *const libc::c_void, b.len()) };
        if n <= 0 {
            return;
        }
        b = &b[n as usize..];
    }
}

static EXIT_NOW_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Registers one function that `exit_now` runs first (the last registration wins). It must not take
/// a lock that another thread can hold: for example, it writes a counters line with `write_stderr`.
pub fn set_exit_now_hook(f: fn()) {
    EXIT_NOW_HOOK.store(f as usize, std::sync::atomic::Ordering::SeqCst);
}

/// Ends the process at once: no exit handlers, no destructors, nothing flushed. For a process whose
/// other threads may sit on locks that such handlers would wait for. Runs the `set_exit_now_hook`
/// function first, if there is one.
pub fn exit_now(code: i32) -> ! {
    let h = EXIT_NOW_HOOK.load(std::sync::atomic::Ordering::SeqCst);
    if h != 0 {
        // SAFETY: only `set_exit_now_hook` stores here, and it stores a `fn()`.
        let f: fn() = unsafe { std::mem::transmute(h) };
        f();
    }
    // SAFETY: `_exit` takes no pointers and does not return.
    unsafe { libc::_exit(code) }
}

/// Sets the scheduling niceness of this process (threads started afterwards inherit it).
pub fn set_niceness(nice: i32) -> bool {
    // SAFETY: plain system call.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0 }
}

/// True while a process with this id exists.
pub fn process_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn atime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.accessed()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Civil date (UTC) of a Unix time in milliseconds: (year, month, day, hour, minute, second, millisecond).
pub fn utc_parts(ms: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    // Days-to-civil, Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60, (ms % 1000) as u32)
}

/// The inverse of `utc_parts` to the second (civil-to-days, the same algorithm); None if out of range.
pub fn ms_of_utc(y: u64, mo: u64, d: u64, h: u64, mi: u64, s: u64) -> Option<u64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 || y < 1970 {
        return None;
    }
    let y = y as i64 - if mo <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (mo as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) as u64 + h * 3600 + mi * 60 + s) * 1000)
}

/// `2026-11-28T23:59:59.123Z`
pub fn rfc3339(ms: u64) -> String {
    let (y, mo, d, h, mi, s, milli) = utc_parts(ms);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

/// `2026-11-28`
pub fn utc_day(ms: u64) -> String {
    let (y, mo, d, ..) = utc_parts(ms);
    format!("{y:04}-{mo:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339(1_795_910_399_123), "2026-11-28T23:59:59.123Z");
        assert_eq!(utc_day(1_795_910_400_000), "2026-11-29");
    }

    #[test]
    fn proc_status() {
        let s = "Name:\tx\nVmRSS:\t  5000 kB\nRssAnon:\t    3000 kB\nRssFile:\t 1900 kB\nRssShmem:\t 100 kB\nVmSwap:\t 24 kB\n";
        assert_eq!(parse_proc_status(s), Some(3124 * 1024));
        assert_eq!(parse_proc_status("VmRSS:\t 7 kB\n"), Some(7 * 1024));
    }

    #[test]
    fn live_figures() {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(footprint_bytes().unwrap() > 100_000);
        }
        assert!(disk_free_bytes(Path::new("/")).is_some());
    }
}
