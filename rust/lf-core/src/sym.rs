//! Names of code addresses of this process, for log lines: the function of the main program (its ELF
//! `.symtab`, which `dladdr` does not see in a static link) or of a shared object (`dladdr`). The
//! program's file is mapped and its function symbols read once (`preload` on a thread of its own, or
//! the first `name`); the table keeps addresses and where each name is in the file (about 20 bytes a
//! function), and a name is read from the file when asked for. Not for signal handlers.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::OnceLock;

struct Table {
    /// Where the program's file is mapped: run-time address = link-time address + `bias`.
    bias: u64,
    /// (link-time start, size, offset of the name in the file), sorted by start.
    funcs: Vec<(u64, u32, u64)>,
    file: File,
}

static TABLE: OnceLock<Option<Table>> = OnceLock::new();

fn u16_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as u64)
}
fn u32_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as u64)
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// A function symbol: start, size, file offset of its name.
type Sym = (u64, u32, u64);

/// The function symbols of a 64-bit little-endian ELF file (`.symtab`, else `.dynsym`): (start,
/// size, file offset of the name), and the file's type.
fn parse(elf: &[u8]) -> Option<(Vec<Sym>, u64)> {
    if elf.get(0..4)? != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return None;
    }
    let e_type = u16_at(elf, 16)?;
    let shoff = u64_at(elf, 0x28)? as usize;
    let shentsize = u16_at(elf, 0x3a)? as usize;
    let shnum = u16_at(elf, 0x3c)? as usize;
    let sh = |i: usize, f: usize, w: u8| -> Option<u64> {
        let o = shoff + i * shentsize + f;
        if w == 4 { u32_at(elf, o) } else { u64_at(elf, o) }
    };
    let pick = |want: u64| (0..shnum).find(|&i| sh(i, 4, 4) == Some(want));
    let sym = pick(2).or_else(|| pick(11))?;
    let (off, size, link, ent) = (sh(sym, 0x18, 8)? as usize, sh(sym, 0x20, 8)? as usize, sh(sym, 0x28, 4)? as usize, sh(sym, 0x38, 8)? as usize);
    let (soff, ssize) = (sh(link, 0x18, 8)? as usize, sh(link, 0x20, 8)? as usize);
    elf.get(soff..soff + ssize)?;
    let mut funcs = Vec::new();
    let ent = if ent == 0 { 24 } else { ent };
    for k in 0..size / ent {
        let o = off + k * ent;
        let info = *elf.get(o + 4)?;
        if info & 0xf != 2 {
            continue; // STT_FUNC only
        }
        let value = u64_at(elf, o + 8)?;
        if value == 0 {
            continue;
        }
        let name_off = u32_at(elf, o)? as usize;
        if name_off >= ssize {
            continue;
        }
        let size = u64_at(elf, o + 16)?.min(u32::MAX as u64) as u32;
        funcs.push((value, size, (soff + name_off) as u64));
    }
    funcs.sort_unstable_by_key(|f| f.0);
    funcs.shrink_to_fit();
    Some((funcs, e_type))
}

/// The file mapped read-only for `f`, then unmapped.
#[cfg(target_os = "linux")]
fn with_mapped<T>(file: &File, f: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    use std::os::unix::io::AsRawFd;
    let len = file.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    // SAFETY: a private read-only mapping of a file we hold open, unmapped before returning; the
    // slice does not outlive it.
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0);
        if p == libc::MAP_FAILED {
            return None;
        }
        let r = f(std::slice::from_raw_parts(p as *const u8, len));
        libc::munmap(p, len);
        r
    }
}

#[cfg(target_os = "linux")]
fn load() -> Option<Table> {
    let exe = std::fs::read_link("/proc/self/exe").ok()?;
    let file = File::open("/proc/self/exe").ok()?;
    let (funcs, e_type) = with_mapped(&file, parse)?;
    // A position-independent program (ET_DYN) is mapped at the start of its first mapping.
    let bias = if e_type == 3 {
        let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
        let path = exe.to_string_lossy().into_owned();
        maps.lines()
            .filter(|l| l.ends_with(path.as_str()))
            .find_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.get(2) == Some(&"00000000")).then(|| u64::from_str_radix(f[0].split('-').next()?, 16).ok()).flatten()
            })?
    } else {
        0
    };
    Some(Table { bias, funcs, file })
}

#[cfg(not(target_os = "linux"))]
fn load() -> Option<Table> {
    None
}

fn in_program(t: &Table, pc: u64) -> Option<String> {
    let a = pc.checked_sub(t.bias)?;
    let i = t.funcs.partition_point(|f| f.0 <= a);
    let (start, size, name) = *t.funcs.get(i.checked_sub(1)?)?;
    // a symbol without a size covers up to the next one
    let end = if size > 0 { start + size as u64 } else { t.funcs.get(i).map_or(u64::MAX, |f| f.0) };
    if a >= end {
        return None;
    }
    let mut buf = [0u8; 512];
    let got = t.file.read_at(&mut buf, name).ok()?;
    let n = buf[..got].split(|&c| c == 0).next()?;
    Some(format!("{}+{:#x}", String::from_utf8_lossy(n), a - start))
}

fn in_object(pc: u64) -> Option<String> {
    // SAFETY: dladdr only reads the loader's tables.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(pc as *const libc::c_void, &mut info) == 0 {
            return None;
        }
        let obj = if info.dli_fname.is_null() { String::new() } else { std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy().into_owned() };
        let obj = obj.rsplit('/').next().unwrap_or("").to_string();
        if info.dli_sname.is_null() {
            return Some(format!("{obj}+{:#x}", pc.wrapping_sub(info.dli_fbase as u64)));
        }
        let sym = std::ffi::CStr::from_ptr(info.dli_sname).to_string_lossy();
        Some(format!("{sym}+{:#x} ({obj})", pc.wrapping_sub(info.dli_saddr as u64)))
    }
}

/// Reads the program's symbols on a thread of its own, so that `name_now` has them later.
pub fn preload() {
    let _ = std::thread::Builder::new().name("lf-symbols".into()).spawn(|| {
        TABLE.get_or_init(load);
    });
}

/// `function+offset` of code address `pc`, or its hex form. Reads the program's symbols first if
/// nothing has (a second or more for a large static program).
pub fn name(pc: u64) -> String {
    TABLE.get_or_init(load);
    name_now(pc)
}

/// `name`, without waiting for the program's symbols: while they are still being read, only shared
/// objects' names (`dladdr`).
pub fn name_now(pc: u64) -> String {
    if pc == 0 {
        return "0x0".into();
    }
    TABLE
        .get()
        .and_then(|t| t.as_ref())
        .and_then(|t| in_program(t, pc))
        .or_else(|| in_object(pc))
        .unwrap_or_else(|| format!("{pc:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    fn a_function_with_a_name() -> u64 {
        a_function_with_a_name as *const () as usize as u64
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_function_of_the_program_has_its_name() {
        let pc = a_function_with_a_name() + 1;
        let n = name(pc);
        assert!(n.contains("a_function_with_a_name"), "{n}");
        assert!(n.ends_with("+0x1"), "{n}");
    }

    #[test]
    fn nothing_is_named_by_its_address() {
        assert_eq!(name(0), "0x0");
        assert!(name(8).starts_with("0x"));
    }
}
