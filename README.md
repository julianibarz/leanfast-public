# leanfast

A drop-in replacement for `lean FILE` that answers with the same standard output and exit code as stock
Lean 4, from one long-lived server that keeps Lean's elaborator, imports, search indexes and earlier
results in memory. Built for a swarm of AI agents that check many small edits of the same files.

- Pinned: Lean v4.33.1 (819816b), Mathlib 0df444a360, FormalConjectures 9097e2f9.
- Platform: Linux x86-64 (the release). A macOS build exists for development only; it lacks the memory
  accounting the server relies on (see Known limits).
- Status (2026-12-13): this tree is release 0.2.0-rc9w-lake-noret, the version behind the lefttosolve.com
  checking service, plus that service's gateway and check pipeline in `lts-api/` (see `lts-api/PINNING.md`).
  Under `no_retention` no bytes of a checked file are kept on disk. Stock Lean stays the authority.
- Build: `linux/make-release.sh VERSION OUTDIR` (see `linux/release/INSTALL.md`); with `LF_STATIC_LEAN=1` it
  links the patched runtime archives in `bin/rc-p7-once-nat-kc5-reclaim11` (built from Lean 4 with the patches in
  `embed/runtime/`, Apache-2.0, see `NOTICE`).

## How it works, in one paragraph

`leanfastd` is one multi-threaded process: a Rust server (scheduler, cache, memory policy, watchdog)
with Lean's elaborator embedded (`lean/Leanfast/Engine.lean`) and parts of Lean's runtime replaced in
Rust (task manager, reference cells, allocator, kernel caches). The client `leanfast` (installed as
`bin/lean`) sends the file and its environment over a Unix socket and prints the answer. The engine
keeps the state after each header and after each command under a signature chain, and reuses a
command's stored messages only when everything that can change them is in its key: the file text, the
toolchain, dependency fingerprints (inode, device, ctime and content of imported `.olean` files),
options, `include_str` files, and, for any command that can read proofs, the proofs above it. When it
cannot prove a reuse safe, it elaborates again. The server never falls back to stock Lean: without a
verdict the client says so, files a bug bundle and exits with a code of its own (table below).

## Install and run a release

A release is a read-only directory built by `linux/make-release.sh`. Full instructions, including
switching a swarm and rolling back: `linux/release/INSTALL.md` (shipped as `INSTALL.md` in every
release) and `docs/SWITCH.md`.

    cd RELEASE && sha256sum --quiet -c SHA256SUMS
    ./install.sh --deps-fingerprint mathlib-0df444a360      # writes ~/.config/leanfast/VERSION/
    ./selftest.sh                                          # prints "selftest PASS"
    nohup bin/leanfastd-run >/dev/null 2>&1 &              # supervised server
    bin/lean FILE.lean                                     # in the directory stock lean would run in
    bin/leanfastd status | bugs | shutdown

Exit codes of `bin/lean`: 0 and 1 are stock's verdict. The others always come with a `leanfast:` line on
stderr: 64 (command line not served), 70 (internal error, bug bundle filed), 75 (no server answered),
124 (timeout), 130 (cancelled), 137 (memory), 134 (the file crashed the server twice).

## Build from source

    LF_STATIC_LEAN=1 linux/build-server.sh            # bin/leanfastd, bin/leanfast, bin/lfengine
    linux/make-release.sh 0.2.0-rcN OUTDIR            # a relocatable release (see the script's header)

Needs Rust 1.97.0 and the pinned Lean toolchain. `LF_STATIC_LEAN=1` links Lean's archives with the Rust
runtime in `bin/rc-p7-once-nat-kc5-reclaim5` (the release default); without it the server loads stock
`libleanshared.so` and has no per-check memory figures.

## Memory policy

The process limits are capped by the machine's RAM: soft 60 %, hard 70 %, abort 80 % (idle restart
45 %), whatever the configuration says. Admission starts a check only while every running check's reservation fits under
the hard limit. A check's reservation grows with what its earlier attempts needed. At the hard limit, the
newest check over its reservation is stopped and retried (it keeps its client and deadline). A check
that alone goes over its own limit is answered 137 "killed", as a stock run would be killed. The server
restarts itself only when it is idle and still holds more than the idle limit. Details:
`rust/leanfast.example.json` (every setting) and `rust/leanfastd/src/sched.rs`.

## Testing

The gate every release passes before it goes to the swarm:

- `cargo test --release` (unit and end-to-end tests, `rust/leanfast/tests/e2e.rs`);
- `tests/difftest.py tests/scen/*.txt`: 118 edit sequences, each version checked by stock and by the
  engine, answers byte-identical;
- `mac/clientcheck.py`: real files through server and client, twice;
- `tests/test_stale_inputs.py`: inputs that are in no command's text (issues #1-#4);
- `tests/mutation_recheck.py`: real merged proofs re-checked under one file name with mutated proofs,
  against stock (`tests/mutation_recheck.README.md`);
- a 250-file soak at 6 concurrent checks on 64 GB machines, judged against stock on the same machine,
  and a blind held-out run; both must show 0 wrong answers.

## Known limits

- **Memory-heavy files.** On heavy files our process holds up to about twice the memory stock's RSS
  shows. A file that stock answers only with most of the machine's memory can time out here where stock
  answers (seen: one held-out file that stock answers in 1,420 s at 44.8 GB on a 62 GB machine). Lowering
  the engine's retained memory is the open work.
- **Idle restarts.** When idle and still holding more than the idle limit, the server restarts to give
  memory back. No check is running then; the next checks start cold until the warm state is reloaded.
- **User `initialize` references.** A file whose imports include a module with `initialize ... : IO.Ref`
  outside the reviewed packages (Lean, Mathlib, Batteries, Aesop, FormalConjectures and their
  dependencies) is checked isolated, with those references reset first, and its result is not cached:
  correct, but at about stock's speed. State that cannot be reset is answered 70.
- **`include_str`.** Files that use it are never served from the whole-file cache; the engine keys the
  command on the included file's content.
- **Static roots.** After a module under a static root (`static_roots`) changes, the server checks
  isolated until it is restarted.
- **Stock nondeterminism.** FormalConjectures' module-docstring linter reports at different positions
  from run to run under `Elab.async`, in stock too (google-deepmind/formal-conjectures#8623); such output
  differs between any two runs, ours or stock's.
- **By design:** `-M`/`--memory` are accepted and ignored; `IO.Process.exit` caught by the file;
  heartbeat counts printed by a file can be up to 1.5 % lower. All in `docs/differences.md`, each with
  its test.
- **Cancelled runaways.** A check that ignores its cancel (an infinite `#eval`) is given up; with the
  release runtime its threads are parked and their memory reclaimed rather than left spinning.
- **macOS.** The macOS build links stock `libleanshared` and has no per-check memory figures, tag
  reclaim or allocator park; it is not meant to serve a swarm.

## Reporting a problem

Open an issue with the file, the command line, the working directory and `LEAN_PATH`, stock's output
and exit code, and leanfast's. Easier: the bug bundle the client names on stderr
(`leanfast: bug filed: ID (DIR)`) has all of that.

## Layout

- `lean/`: the engine (Lean) and its C shims. `rust/`: server, client, shared config. `embed/`: the
  server's link with Lean and the runtime. `kernel/`: the Rust kernel. `native/`: native tactic
  libraries. `linux/`, `mac/`: build, release and run scripts. `tests/`: differential and system tests.
  `docs/`: design notes and reports (`docs/differences.md`, `docs/SWITCH.md`).

## License

BSD 3-Clause (see `LICENSE`). Third-party parts (patched Lean 4 runtime under Apache-2.0, mimalloc and
nano-lean under MIT, Rust crates) keep their own licenses; see `NOTICE`.
