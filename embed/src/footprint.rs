//! The process's memory footprint for the engine (`lf_host_footprint`, called from Lean's
//! `Leanfast.memoryNow`): the figure the server's memory policy goes by (`lf_core::platform`),
//! computed without the Rust allocator, because check threads call it while they may be stopped
//! by force.

/// Linux: RssAnon + RssShmem + VmSwap of /proc/self/status (VmRSS on kernels without RssAnon).
/// macOS: `ri_phys_footprint`. 0 when it cannot be read.
#[no_mangle]
pub extern "C" fn lf_host_footprint() -> u64 {
    footprint().unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn footprint() -> Option<u64> {
    let mut buf = [0u8; 16384];
    let n = unsafe {
        let fd = libc::open(c"/proc/self/status".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let mut n = 0usize;
        loop {
            let r = libc::read(fd, buf[n..].as_mut_ptr() as *mut libc::c_void, buf.len() - n);
            if r <= 0 {
                break;
            }
            n += r as usize;
            if n == buf.len() {
                break;
            }
        }
        libc::close(fd);
        n
    };
    parse_status(&buf[..n])
}

#[cfg(target_os = "macos")]
fn footprint() -> Option<u64> {
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let rc = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
        );
        (rc == 0).then_some(info.ri_phys_footprint)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn footprint() -> Option<u64> {
    None
}

/// The same sum as `lf_core::platform` takes from /proc/PID/status, in bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_status(status: &[u8]) -> Option<u64> {
    let field = |name: &[u8]| -> Option<u64> {
        let line = status.split(|&c| c == b'\n').find(|l| l.starts_with(name))?;
        let digits = line[name.len()..].iter().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit());
        let mut v: u64 = 0;
        let mut any = false;
        for d in digits {
            v = v.checked_mul(10)?.checked_add((d - b'0') as u64)?;
            any = true;
        }
        any.then_some(v)
    };
    let total = match field(b"RssAnon:") {
        Some(a) => a.checked_add(field(b"RssShmem:").unwrap_or(0))?,
        None => field(b"VmRSS:")?,
    };
    total.checked_add(field(b"VmSwap:").unwrap_or(0))?.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status() {
        let s = b"Name:\tx\nVmRSS:\t  900 kB\nRssAnon:\t  100 kB\nRssFile:\t  700 kB\nRssShmem:\t  20 kB\nVmSwap:\t  3 kB\n";
        assert_eq!(parse_status(s), Some(123 * 1024));
        assert_eq!(parse_status(b"VmRSS:\t  900 kB\n"), Some(900 * 1024));
        assert_eq!(parse_status(b"Name:\tx\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agrees_with_the_server() {
        let ours = lf_host_footprint();
        let theirs = lf_core::platform::footprint_bytes().unwrap();
        assert!(ours > 0 && ours.abs_diff(theirs) < 64 << 20, "{ours} vs {theirs}");
    }
}
