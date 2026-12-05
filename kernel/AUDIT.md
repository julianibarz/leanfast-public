# nano-lean source audit (before first build)

Subject: github.com/sdiehl/nano-lean at a9f57bb98ef52713ff24a248c50189de0faa8502 (v0.4.4, MIT),
checkout /home/claude/third_party/nano-lean, plus the 164 crates in its Cargo.lock
(all from crates.io, checksums in the lock file; vendored for reading with
`cargo vendor --locked` into /home/claude/third_party/nano-lean-vendor, 119 MB; vendoring downloads
and unpacks, it runs no crate code). 129 of the 164 compile for x86_64 Linux
(`cargo tree --locked --offline --target x86_64-unknown-linux-gnu -e normal,build`).

## What was read

Read in full (every line):
- nano-lean: `Cargo.toml`, `build.rs`, `.cargo/config.toml`, `rust-toolchain.toml`, `README.md`,
  `docs/TRUST.md`, `src/lib.rs`, `src/bin/nl-fast.rs`, `src/bin/nl-watch.rs`, `src/fast.rs`,
  `src/import/mod.rs`, `src/import/blean.rs`, `src/cache/mod.rs`, `src/cache/key.rs` (first half),
  `src/term/{mod,arena,ptr,decl,intern,name,names,ctx}.rs`, `src/checker/{env,mod}.rs`,
  `src/value_checker/session.rs`, `src/parallel.rs` (to the Linux memory probe).
- olean-export 0.6.0 (same author; this is the `.olean` reader): `src/lib.rs`, `error.rs`, `olean.rs`,
  `env/{mod,decode,term,table,reload,walk}.rs`, `export.rs`, `record.rs`, `key.rs`, `accepted.rs`,
  `blean.rs`, `info.rs` (first third).
- Build scripts that run on Linux: crossbeam-{deque,epoch,utils}, generic-array, inotify-sys,
  lalrpop-util, num-traits, parking_lot_core 0.9.12, rayon-core, quote, serde, serde_json, zmij,
  libmimalloc-sys (all in full); blake3, libc, portable-atomic, proc-macro2, serde_core, thiserror
  (every line that mentions a process, a file, the environment or a URL).
- unbound-derive (proc macro, same author): head of `src/lib.rs`; it only uses syn/quote.

Searched, not read line by line (patterns: `std::net`, sockets, `http`, `Command`, `process::`,
`fork`, `exec`, `libc::`, `std::fs`, `File::`, `OpenOptions`, `remove_*`, `rename`, `create_dir`,
`env::`, `set_var`, `mmap`, `unsafe`, `extern "C"`, `temp_dir`, `current_exe`):
- the rest of nano-lean `src/` (kernel, checker, value_checker, export, mutate, parser: about 20k lines
  of term manipulation), each `unsafe` block looked at in context;
- the rest of olean-export, unbound, offsides (no `unsafe`, no fs/process/net outside the lines below);
- the `src/` of the proc-macro crates clap_derive, logos-derive, logos-codegen, serde_derive,
  thiserror-impl and of the build-time generator lalrpop.
Not audited: the other ~110 widely used crates (regex, hashbrown, rayon, clap, ...), taken as published
on crates.io under the locked checksums.

## Findings

Network: none. No socket, HTTP or DNS use anywhere in nano-lean, olean-export, unbound, offsides or
any build script. `notify` (file watching, used only by `nl-watch`) pulls in `mio`, which can open
sockets but is only used for inotify here.

Processes:
- `build.rs` runs `$RUSTC -vV` (hashes the output into `NL_SOURCE_HASH`).
- dependency build scripts run `$RUSTC --version` and small compile probes into `OUT_DIR`
  (proc-macro2, thiserror, libc, quote, serde, serde_core, zmij, num-traits via autocfg);
  blake3 and libmimalloc-sys run the C compiler (`cc` crate) on sources shipped inside the crates.
- `nl-ref --export-parallel` re-executes its own binary as workers (`src/parallel.rs`).
- `nl-mutate` runs checker binaries given on its command line.
- `nl-watch` runs `sh -c "<build command>"` (default `lake build MODULES`), `lake env printenv`, and
  signals the child's process group.
- `nl-fast` (the only binary we build) and the library paths we call start no process.

File system:
- reads: the export or `.olean` files named on the command line or found through `LEAN_PATH` /
  `LEAN_SYSROOT` (olean-export maps them read-only, `MAP_POPULATE`); `nano-lean.toml` in the working
  directory if present (or `--config`); `--only`, `--prelude` and `--cache` files; `/proc/<pid>/status`
  (only `nl-ref --export-parallel`).
- writes: only the `--cache FILE` store, via `FILE.tmp.<pid>` + rename, creating parent directories
  (`olean_export::accepted::save`); `nl-mutate` writes `$TMPDIR/nl-mutate-<pid>.ndjson` and `--out DIR`.
  `build.rs` reads every file under `src/`; lalrpop writes the generated parser into `OUT_DIR`.
- Nothing writes outside paths given by the caller.

Environment: `LEAN_PATH`, `LEAN_SYSROOT` (search path); `NANO_LEAN_TRACE`, `NANO_LEAN_PROGRESS`,
`GITHUB_ACTIONS` (reference kernel only); a stats variable behind the off-by-default `vstats` feature.

Other behaviour to know when embedding:
- `nl-fast` installs mimalloc as the global allocator and calls `mi_collect` / `mi_option_set`
  (`fast::release_import_memory`). The library crate links libmimalloc-sys regardless.
  Our wrapper does not call that function and does not set a global allocator.
- `nl-fast` installs SIGINT/SIGTERM handlers when `--cache` is on (`_exit(130)`); library code does not.
- Worker threads get 256 MiB stacks; the checker measures its own stack with `pthread_getattr_np` and
  reads the stack pointer with inline asm to decline (not crash) on deep recursion.
- Tagged pointers assume 48-bit user addresses (x86_64, aarch64); construction panics otherwise.
- `[profile.release]` sets `panic = "abort"`: a panic inside the kernel kills the process. A wrapper
  that must survive kernel bugs has to build with `panic = "unwind"` and catch at the boundary.
- Unsafe and partial declarations are dropped by the `.olean` reader and refused by the importer.
- No support for `Lean.reduceBool` / `Lean.reduceNat` (`native_decide`): such proofs cannot be accepted.

## Side effect of my own (not nano-lean's code)

Running `cargo --version` with the working directory inside the checkout made rustup read its
`rust-toolchain.toml` (channel 1.97.1, components clippy, llvm-tools, rustfmt) and download that
toolchain from the official Rust distribution into /root/.rustup. This happened before the audit was
finished. It is the stock Rust toolchain, not nano-lean code; the default toolchain (stable 1.97.0) is
unchanged. All later cargo calls for the checkout run offline in a network-less namespace.

## How it is built here

`/home/claude/build/nl-build.sh`: `unshare -n` (no network interface), `env -i` (no proxy variables or
tokens in the environment), `cargo build --release --locked --offline -j 2` with crates.io replaced by
the vendored directory, target directory outside the checkout. No install script is run. The checkout
stays at the pinned commit with a clean `git status`.

## What the wrapper (`lf-kernel`) uses, and the patch

The crate links nano-lean as a library and calls only: `import::blean::Records` (the in-memory
record sink), `olean_export::{Env::load_with, Exporter, resolve}` (reading `.olean` files, at load
time only), `term::*` (node types, `Arena`, `Dag`, `mk`), `value_checker::Session`, `checker::{Limits,
Adapter}` and the failure types. It does not use nano-lean's binaries, cache files, config files,
progress output, signal handlers, `sh`/`lake` spawning or the mimalloc allocator. No global allocator
is set. The crate is built with `panic = "unwind"` and catches a kernel panic at the call boundary.

`patches/nano-lean-layered-store.patch` (7 files, 11 hunks, read in full since I wrote it):
`Store` gains `base: Option<&Store>` and `offset`, an accessor `Store::declar(i)` and five
`find_*` lookups that try the base first; the two checkers' declaration lookups and `Ctx`'s
canonicalisation go through them; the importer sets `base: None, offset: 0`. With no base the code
paths are the ones upstream has. Nothing else in the checkout is changed; `scripts/
prepare-nano-lean.sh` recreates the patched tree from the pinned commit (verified identical to the
tree the tests ran against).

A behaviour of olean-export found while testing, not a defect: `Exporter::all()` follows
lean4export and leaves out auxiliary constants (a name component starting with `_`) that nothing
exported mentions. For Init+Std+Lean that is 32,118 of 203,120 constants. A later file can mention
any of them (first hit: `imp_self._simp_1`), so `Library::load` exports `env.order` in full.

Build and test of the wrapper: `scripts/cargo-offline.sh build --release` / `test --release`
(same isolation as above: no network namespace, scrubbed environment, vendored crates, `-j 2`).
