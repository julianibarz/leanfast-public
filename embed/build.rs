//! Links the Lean check engine into this crate.
//!
//! Inputs (environment):
//!   LEAN_SYSROOT       toolchain root; default: the container's pinned toolchain, else
//!                      `lean --print-prefix` from PATH.
//!   LF_ENGINE_OBJ_DIR  directory holding Leanfast/*.o (Export.o and every module it imports) as
//!                      produced by lean/build.sh; default ../lean/build.
//!   LF_STATIC_LEAN=1   Linux: link Lean's static archives into the binary (see `static_lean_args`)
//!                      instead of libleanshared.so.
//!   LF_LEANRT_ARCHIVE  with LF_STATIC_LEAN=1: the runtime archive to link instead of libleanrt.a.
//!   LF_LEANCPP_ARCHIVE with LF_STATIC_LEAN=1: the archive to link instead of libleancpp.a.
//!
//! The only compiler used is the toolchain's own clang (through `bin/leanc`), for the shim.
//! Linking the final binary is done by cargo's linker as usual.
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(cmd: &mut Command) {
    let shown = format!("{cmd:?}");
    let st = cmd.status().unwrap_or_else(|e| panic!("cannot run {shown}: {e}"));
    assert!(st.success(), "{shown} failed with {st}");
}

fn sysroot() -> PathBuf {
    if let Some(p) = env::var_os("LEAN_SYSROOT") {
        return p.into();
    }
    let pinned = Path::new("/home/claude/tc/lean-4.33.1-linux");
    if pinned.join("bin/lean").exists() {
        return pinned.into();
    }
    let out = Command::new("lean")
        .arg("--print-prefix")
        .output()
        .expect("LEAN_SYSROOT is not set and `lean` is not on PATH");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let root = sysroot();
    let obj_dir = env::var_os("LF_ENGINE_OBJ_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../lean/build"));
    // Every module of the engine: whichever of them Export.o needs is pulled out of the archive.
    let mod_dir = obj_dir.join("Leanfast");
    let export = mod_dir.join("Export.o");
    assert!(export.exists(), "{} is missing: run lean/build.sh first", export.display());
    let mut engine_objs: Vec<PathBuf> = std::fs::read_dir(&mod_dir)
        .expect("engine object directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "o"))
        .collect();
    engine_objs.sort();
    println!("cargo:rerun-if-changed={}", mod_dir.display());
    for o in &engine_objs {
        println!("cargo:rerun-if-changed={}", o.display());
    }
    let shim_src = manifest.join("shim/lf_shim.c");
    println!("cargo:rerun-if-changed={}", shim_src.display());
    println!("cargo:rerun-if-env-changed=LEAN_SYSROOT");
    println!("cargo:rerun-if-env-changed=LF_ENGINE_OBJ_DIR");

    // leanc adds the include path and the flags Lean's own C output is compiled with.
    let shim_obj = out.join("lf_shim.o");
    // LF_SHIM_CFLAGS: extra flags for the shim (for example -mcpu=native).
    println!("cargo:rerun-if-env-changed=LF_SHIM_CFLAGS");
    let extra = env::var("LF_SHIM_CFLAGS").unwrap_or_default();
    run(Command::new(root.join("bin/leanc"))
        .args(extra.split_whitespace())
        .args(["-O2", "-DNDEBUG", "-Wall", "-c", "-o"])
        .arg(&shim_obj)
        .arg(&shim_src));
    let hook_src = manifest.join("shim/lf_taskhook.c");
    println!("cargo:rerun-if-changed={}", hook_src.display());
    let hook_obj = out.join("lf_taskhook.o");
    // In a static link the runtime's code is not libleanshared's: the hook's byte patterns do not
    // apply, and scanning for them can fault. The hook then reports itself unavailable (status 5).
    let static_lean = env::var("LF_STATIC_LEAN").is_ok_and(|v| v == "1");
    run(Command::new(root.join("bin/leanc"))
        .args(extra.split_whitespace())
        .args(static_lean.then_some("-DLF_STATIC_LEAN"))
        .args(["-O2", "-DNDEBUG", "-Wall", "-c", "-o"])
        .arg(&hook_obj)
        .arg(&hook_src));

    // Static link only: the lock-counting wrappers (`-Wl,--wrap=`, see `static_lean_args`); in a
    // dynamic link nothing references them and the archive member stays out.
    let locks_src = manifest.join("shim/lf_locks.c");
    println!("cargo:rerun-if-changed={}", locks_src.display());
    let locks_obj = out.join("lf_locks.o");
    run(Command::new(root.join("bin/leanc"))
        .args(extra.split_whitespace())
        .args(["-O2", "-DNDEBUG", "-Wall", "-c", "-o"])
        .arg(&locks_obj)
        .arg(&locks_src));

    // One archive: the shim and the engine's objects. Cargo carries it to whatever links us.
    let lib = out.join("liblfengine.a");
    let _ = std::fs::remove_file(&lib);
    // The toolchain's own archiver where it ships one, else the system's.
    let ar = Some(root.join("bin/llvm-ar")).filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from("ar"));
    run(Command::new(ar)
        .arg("rcs")
        .arg(&lib)
        .arg(&shim_obj)
        .arg(&hook_obj)
        .arg(&locks_obj)
        .args(&engine_objs));
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=lfengine");

    // Lean itself: runtime, kernel, Init/Std/Lean. On Linux and macOS the whole of it is in
    // libleanshared; libInit_shared and libleanshared_{1,2} are empty there (src/stdlib.make.in).
    let lean_lib = root.join("lib/lean");
    println!("cargo:rerun-if-env-changed=LF_STATIC_LEAN");
    println!("cargo:rerun-if-env-changed=LF_LEANRT_ARCHIVE");
    println!("cargo:rerun-if-env-changed=LF_LEANCPP_ARCHIVE");
    if env::var("LF_STATIC_LEAN").is_ok_and(|v| v == "1") {
        assert!(target_os == "linux", "LF_STATIC_LEAN=1 is implemented for Linux only");
        let engine_members: Vec<String> =
            engine_objs.iter().map(|o| o.file_name().unwrap().to_string_lossy().into_owned()).collect();
        let args = static_lean_args(&root, &out, &engine_members);
        // A link argument applies to this package's binaries only: dependents (host/) read the
        // list from DEP_LFENGINE_STATIC_LINK_ARGS.
        for a in &args {
            println!("cargo:rustc-link-arg={a}");
        }
        println!("cargo:static_link_args={}", args.join("\x1f"));
        println!("cargo:lean_lib_dir={}", lean_lib.display());
        println!("cargo:lean_sysroot={}", root.display());
        println!("cargo:rustc-env=LF_DEFAULT_SYSROOT={}", root.display());
        return;
    }
    println!("cargo:rustc-link-search=native={}", lean_lib.display());
    println!("cargo:rustc-link-lib=dylib=leanshared");
    if target_os == "linux" {
        // libleanshared's own NEEDED entries; named here because rustc links with --as-needed
        // and the engine objects reference libm directly.
        println!("cargo:rustc-link-lib=dylib=m");
        println!("cargo:rustc-link-lib=dylib=dl");
        println!("cargo:rustc-link-lib=dylib=pthread");
    }

    // rpath: applies to this package's own binaries only. A dependent crate adds the same line
    // in its build script, reading DEP_LFENGINE_LEAN_LIB_DIR.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lean_lib.display());
    // `exit` and `_Exit` of the shim must be what libleanshared's calls find (lf_shim.c): exported.
    // Same for dependents: they add these lines when `export_exit` is set.
    if target_os == "linux" {
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=exit");
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=_Exit");
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=abort");
        // the runtime's allocation slow path asks it whether to park a given-up check's thread
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=lf_alloc_slow_hook");
        println!("cargo:export_exit=1");
    }
    println!("cargo:lean_lib_dir={}", lean_lib.display());
    println!("cargo:lean_sysroot={}", root.display());
    println!("cargo:rustc-env=LF_DEFAULT_SYSROOT={}", root.display());
}

/// Linker arguments that link Lean statically, after the recipe of `leanc --print-ldflags`
/// (the static one, as `bin/lean`'s own link would be): every archive of libleanshared, whole, so
/// that the process holds every compiled Lean function as libleanshared does, and exported, so
/// that the IR interpreter's `dlsym(RTLD_DEFAULT, ...)` finds them (else it interprets them, or
/// fails on an `@[extern]`). libunwind as in libleanshared, which carries and exports it.
/// `LF_LEANRT_ARCHIVE` replaces libleanrt.a (a patched runtime); see `split_runtime` for an archive
/// that carries more than the stock members.
///
/// Two more, for the careful stop (embed/shim/lf_shim.c `lf_shim_stop_unsafe`):
/// - `lean_text.ld` gathers the text of Lean's code (Lean's archives, the runtime's stock-named
///   members, GMP, the engine's modules) in one output section, `lean_text`, between
///   `lf_lean_text_start` and `lf_lean_text_end`. A stop anywhere else in the executable (Rust, the
///   shim, libc++, libc++abi, libunwind, libuv, OpenSSL, a Rust runtime's own crates) is refused: code
///   added there later, with whatever locks it takes, is covered without a change here.
/// - `--wrap` of the pthread mutex and rwlock calls, libc++'s shared mutexes and the C++ static-init
///   guards (embed/shim/lf_locks.c): a thread that holds one of them, in Lean's code too, is refused.
fn static_lean_args(root: &Path, out: &Path, engine_members: &[String]) -> Vec<String> {
    let lib = root.join("lib");
    let lean = lib.join("lean");
    let stock_rt = lean.join("libleanrt.a");
    let rt = env::var_os("LF_LEANRT_ARCHIVE").map(PathBuf::from).unwrap_or_else(|| stock_rt.clone());
    // relink when a rebuilt archive replaces the one at the same path
    println!("cargo:rerun-if-changed={}", rt.display());
    let (rt, rt_extra) = if rt == stock_rt { (rt, None) } else { split_runtime(root, &rt, &stock_rt, out) };
    // the runtime's Lean code: the members named as in the stock archive (all of them unless split)
    let rt_members = if rt_extra.is_some() { archive_members(root, &stock_rt) } else { vec!["*".to_string()] };
    let script = out.join("lean_text.ld");
    std::fs::write(&script, lean_text_script(&rt, &rt_members, engine_members)).expect("write lean_text.ld");
    // LF_LEANCPP_ARCHIVE replaces libleancpp.a (embed/runtime/build-leancpp.sh: the IR interpreter
    // patched for native library code)
    let cpp = env::var_os("LF_LEANCPP_ARCHIVE").map(PathBuf::from).unwrap_or_else(|| lean.join("libleancpp.a"));
    println!("cargo:rerun-if-changed={}", cpp.display());
    let p = |d: &Path, n: &str| d.join(n).display().to_string();
    let mut a = vec![
        // the toolchain's lld: a GNU ld link of 300 MB of archives takes minutes and gigabytes
        format!("-B{}", root.join("bin").display()),
        "-fuse-ld=lld".to_string(),
        "-Wl,--export-dynamic".to_string(),
        // the kernel-accept cache's hook (lean/declhook.c): the callers in libLean.a reach the wrapper,
        // the definition in libleancpp.a stays reachable as __real_lean_elab_add_decl
        "-Wl,--wrap=lean_elab_add_decl".to_string(),
        // the stock index builds of exact?, apply? and rw? made stoppable (lean/discrhook.c): the callers
        // in libLean.a (LibrarySearch, Rewrites) reach the wrappers
        "-Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatches___redArg".to_string(),
        "-Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg".to_string(),
        // the premise selectors' first uses charged (lean/discrhook.c): the callers in MePo and SineQuaNon
        "-Wl,--wrap=l_Lean_LibrarySuggestions_symbolFrequency___redArg".to_string(),
        "-Wl,--wrap=l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg".to_string(),
        // export-local frequency caches, including accesses from inlined stock getters
        "-Wl,--wrap=lean_st_ref_get".to_string(),
        "-Wl,--wrap=lean_st_ref_set".to_string(),
        "-Wl,--whole-archive".to_string(),
        cpp.display().to_string(),
        p(&lean, "libLean.a"),
        p(&lean, "libStd.a"),
        p(&lean, "libInit.a"),
        rt.display().to_string(),
        "-Wl,--no-whole-archive".to_string(),
    ];
    if let Some(x) = rt_extra {
        a.push(x.display().to_string());
    }
    for n in ["libuv.a", "libgmp.a", "libssl.a", "libcrypto.a", "libc++.a", "libc++abi.a", "libunwind.a"] {
        a.push(p(&lib, n));
    }
    for l in ["-lpthread", "-ldl", "-lrt", "-lm"] {
        a.push(l.to_string());
    }
    a.push(format!("-Wl,-T,{}", script.display()));
    for w in LOCK_CALLS {
        a.push(format!("-Wl,--wrap={w}"));
    }
    a
}

/// The calls embed/shim/lf_locks.c counts.
const LOCK_CALLS: &[&str] = &[
    "pthread_mutex_lock", "pthread_mutex_trylock", "pthread_mutex_timedlock", "pthread_mutex_unlock",
    "pthread_rwlock_rdlock", "pthread_rwlock_wrlock", "pthread_rwlock_tryrdlock", "pthread_rwlock_trywrlock",
    "pthread_rwlock_timedrdlock", "pthread_rwlock_timedwrlock", "pthread_rwlock_unlock",
    "_ZNSt3__119__shared_mutex_base4lockEv", "_ZNSt3__119__shared_mutex_base11lock_sharedEv",
    "_ZNSt3__119__shared_mutex_base8try_lockEv", "_ZNSt3__119__shared_mutex_base15try_lock_sharedEv",
    "_ZNSt3__119__shared_mutex_base6unlockEv", "_ZNSt3__119__shared_mutex_base13unlock_sharedEv",
    "_ZNSt3__118shared_timed_mutex4lockEv", "_ZNSt3__118shared_timed_mutex11lock_sharedEv",
    "_ZNSt3__118shared_timed_mutex8try_lockEv", "_ZNSt3__118shared_timed_mutex15try_lock_sharedEv",
    "_ZNSt3__118shared_timed_mutex6unlockEv", "_ZNSt3__118shared_timed_mutex13unlock_sharedEv",
    "__cxa_guard_acquire", "__cxa_guard_release", "__cxa_guard_abort",
];

/// The linker script (an addition to the default layout: INSERT) for section `lean_text`.
fn lean_text_script(rt: &Path, rt_members: &[String], engine_members: &[String]) -> String {
    let text = "(.text .text.*)";
    let mut lines = Vec::new();
    for a in ["libleancpp.a", "libLean.a", "libStd.a", "libInit.a", "libgmp.a"] {
        lines.push(format!("    *{a}:*{text}"));
    }
    let rt_name = rt.file_name().unwrap().to_string_lossy();
    for m in rt_members {
        lines.push(format!("    *{rt_name}:{m}{text}"));
    }
    // the engine's Lean modules and declhook.o, not the shim's objects; cargo bundles liblfengine.a
    // into this crate's rlib, which is what the final link reads them from
    for m in engine_members {
        lines.push(format!("    *liblf_lean-*.rlib:{m}{text}"));
        lines.push(format!("    *liblfengine.a:{m}{text}"));
    }
    format!(
        "/* generated by embed/build.rs: Lean's code, for the careful stop (lf_shim_stop_unsafe) */\nSECTIONS\n{{\n  \
         lean_text : ALIGN(64)\n  {{\n    lf_lean_text_start = .;\n{}\n    lf_lean_text_end = .;\n  }}\n}}\nINSERT BEFORE .text;\n",
        lines.join("\n")
    )
}

fn archive_members(root: &Path, a: &Path) -> Vec<String> {
    let o = Command::new(root.join("bin/llvm-ar")).arg("t").arg(a).output().expect("llvm-ar t");
    assert!(o.status.success(), "llvm-ar t {} failed", a.display());
    String::from_utf8(o.stdout).expect("member names").lines().map(str::to_string).collect()
}

/// Splits a replacement runtime archive in two when it carries more than the stock members, for
/// example a Rust staticlib (the Rust runtime's crates plus its copy of std, core, alloc,
/// compiler_builtins and the allocator shim, which linked whole collide with the binary's own).
/// Linked whole, from `<out>/leanrt-whole.a`: the members named as in the stock libleanrt.a, and the
/// other members that have a static constructor (`.init_array`), unless they belong to a Rust
/// standard library copy (std's constructors are the binary's own); nothing references a
/// constructor, so a plain archive link would drop it. Everything else goes to `<out>/leanrt-plain.a`,
/// linked as an ordinary archive after it, so only what is referenced is taken.
fn split_runtime(root: &Path, rt: &Path, stock: &Path, out: &Path) -> (PathBuf, Option<PathBuf>) {
    let ar = root.join("bin/llvm-ar");
    let list = |a: &Path| -> Vec<String> {
        let o = Command::new(&ar).arg("t").arg(a).output().expect("llvm-ar t");
        assert!(o.status.success(), "llvm-ar t {} failed", a.display());
        String::from_utf8(o.stdout).expect("member names").lines().map(str::to_string).collect()
    };
    let stock_names: std::collections::HashSet<String> = list(stock).into_iter().collect();
    let names = list(rt);
    if names.iter().all(|n| stock_names.contains(n)) {
        println!("cargo:warning=runtime archive {}: {} members, all stock-named, linked whole", rt.display(), names.len());
        return (rt.to_path_buf(), None);
    }
    let mut seen = std::collections::HashSet::new();
    for n in &names {
        assert!(seen.insert(n.clone()), "{}: member name {n} occurs twice; cannot split by name", rt.display());
    }
    let dir = out.join("leanrt-split");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir leanrt-split");
    run(Command::new(&ar).current_dir(&dir).arg("x").arg(rt));
    let (mut whole, mut plain, mut ctors) = (Vec::new(), Vec::new(), 0);
    for n in &names {
        if stock_names.contains(n) {
            whole.push(n.clone());
        } else if !rust_sysroot_member(n) && has_init_array(&dir.join(n)) {
            whole.push(n.clone());
            ctors += 1;
        } else {
            plain.push(n.clone());
        }
    }
    let mk = |name: &str, members: &[String]| -> PathBuf {
        let a = out.join(name);
        let _ = std::fs::remove_file(&a);
        run(Command::new(&ar).current_dir(&dir).arg("rcs").arg(&a).args(members));
        a
    };
    let w = mk("leanrt-whole.a", &whole);
    let p = mk("leanrt-plain.a", &plain);
    println!(
        "cargo:warning=runtime archive {}: {} members linked whole ({} stock-named, {} with a constructor), {} as a plain archive",
        rt.display(), whole.len(), whole.len() - ctors, ctors, plain.len()
    );
    (w, Some(p))
}

/// Whether an archive member belongs to a Rust staticlib's copy of the standard library: named
/// `<crate>-<hash>.<...>.rcgu.o` for one of the sysroot crates, or compiler_builtins' C objects,
/// `<16 hex digits>-<name>.o`.
fn rust_sysroot_member(n: &str) -> bool {
    const CRATES: &[&str] = &["std", "core", "alloc", "compiler_builtins", "panic_abort", "panic_unwind", "unwind",
        "std_detect", "rustc_std_workspace_core", "rustc_std_workspace_alloc", "rustc_std_workspace_std", "hashbrown",
        "addr2line", "gimli", "object", "miniz_oxide", "adler2", "memchr", "cfg_if", "rustc_demangle", "libc"];
    match n.split_once('-') {
        Some((krate, rest)) if CRATES.contains(&krate) && rest.contains(".rcgu.o") => true,
        Some((h, rest)) => h.len() == 16 && h.bytes().all(|c| c.is_ascii_hexdigit()) && !rest.contains(".rcgu."),
        None => false,
    }
}

/// Whether an ELF64 little-endian object has a section named `.init_array` or `.init_array.*`.
fn has_init_array(obj: &Path) -> bool {
    let b = match std::fs::read(obj) { Ok(b) => b, Err(_) => return false };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return false;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
    let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
    let (shoff, shentsize, shnum, shstrndx) = (u64_at(0x28), u16_at(0x3a), u16_at(0x3c), u16_at(0x3e));
    if shoff == 0 || shentsize < 64 || shstrndx >= shnum || shoff + shnum * shentsize > b.len() {
        return false;
    }
    let sh = |i: usize| shoff + i * shentsize;
    let strtab = u64_at(sh(shstrndx) + 0x18);
    (0..shnum).any(|i| {
        let off = strtab + u32_at(sh(i));
        let name = b.get(off..).map(|r| r.split(|&c| c == 0).next().unwrap_or(&[])).unwrap_or(&[]);
        name == b".init_array" || name.starts_with(b".init_array.")
    })
}
