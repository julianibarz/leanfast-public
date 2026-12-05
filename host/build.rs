//! The binary loads libleanshared from the toolchain it was built against, or, with `LF_RPATH`, from
//! that run path (a release uses `$ORIGIN/../toolchain/lib/lean`).
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LF_RPATH");
    if let Ok(args) = std::env::var("DEP_LFENGINE_STATIC_LINK_ARGS") {
        // LF_STATIC_LEAN=1 (embed/build.rs): Lean is linked into the executable
        for a in args.split('\x1f').filter(|a| !a.is_empty()) {
            println!("cargo:rustc-link-arg={a}");
        }
        return;
    }
    match std::env::var("LF_RPATH") {
        Ok(path) if !path.is_empty() => println!("cargo:rustc-link-arg=-Wl,-rpath,{path}"),
        _ => {
            if let Ok(dir) = std::env::var("DEP_LFENGINE_LEAN_LIB_DIR") {
                println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
            }
        }
    }
    // The shim's `exit` and `_Exit` turn `IO.Process.exit` in a checked file into that check's answer.
    if std::env::var("DEP_LFENGINE_EXPORT_EXIT").is_ok() {
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=exit");
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=_Exit");
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=abort");
        // the runtime's allocation slow path asks it whether to park a given-up check's thread
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=lf_alloc_slow_hook");
    }
}
