# Prebuilt-index heartbeat clocks

`lf_ix_first` places each use on a simulated stock clock: wall time plus builds charged to that branch.
The per-index window is `FirstUse.ns`, measured around stock's own call in `measureCharges`. `chargeMs`
is the total priming measurement pass and never supplies that window.

An asynchronous theorem inherits the accumulated build delay of its spawning command, plus any wait
for an index build occupying the pool at that simulated spawn time. Previously `lf_ix_delay` kept only
the latter wait. A theorem following a synchronous first search therefore lost that search's build time
and appeared to race a build that stock had already finished. Each command now records its delay beside
its simulated start; the theorem inherits that snapshot, rather than the main thread's later delay.
Actual overlapping uses still pay for their builds.

Successful `prime` log events include `bytes` and `bytesKind: "process-private-growth"`. This is
`max(0, privateBytes_after - privateBytes_before)` around `buildIndexSet`, before the charge pass.
It is process growth, not an index's serialized or retained size: concurrent allocations, releases and
allocator reuse affect it. It is `null` when the memory probe is unavailable. Existing budget accounting
still uses its own entry estimate and capped process growth.

The charge pass remains separate. `buildIndexSet` uses bounded dedicated chunk tasks or runs chunks on
the priming thread, and can overlay only newly imported modules on a base. Stock's full build uses the
pool and fresh references; the measured heartbeat delta also depends on the dropped-key evaluation's
caller-local caches and name generator, and subtracts an installed-tree call and cache merging. Merely
counting the prebuild's heartbeats would change the charge, especially for derived sets. Reusing that
build while preserving identical charges requires a larger change to construction and measurement.

The small integration regression uses `import Lean` for the tactic heartbeat logger. The deterministic
clock test isolates the scheduling bug without imports; the optional Mathlib probe covers the reported
large-index case, with tolerances of 5,000 heartbeats for the three search deltas and 12,000 for `rw?`.
The ordinary after-first-search regressions keep the usual 500-heartbeat tolerance.

On Linux, from the repository root, rebuild the static host and run:

```sh
export LEAN_SYSROOT=/home/claude/tc/lean-4.33.1-linux
export LEAN="$LEAN_SYSROOT/bin/lean" LEANFAST_SYSROOT="$LEAN_SYSROOT"
export LF_STATIC_LEAN=1 LF_BUILD="$PWD/lean/build"
nice -n 10 bash lean/build.sh
export LF_ENGINE_OBJ_DIR="$LF_BUILD"
nice -n 10 cargo build --manifest-path rust/Cargo.toml --release --locked -j 2
nice -n 10 cargo build --manifest-path host/Cargo.toml --release --locked -j 2
export LF_SERVER="$PWD/host/target/release/leanfastd"
export LF_CLIENT="$PWD/rust/target/release/leanfast"
python3 tests/test_index_heartbeat_helpers.py
nice -n 10 python3 tests/test_index_clock.py
LF_JOBS=2 nice -n 10 python3 tests/test_index_heartbeats.py
```

For Mathlib, set `MATHLIB_LEAN_PATH` to the absolute search path containing the pinned Mathlib and all
its dependencies, then use the same rebuilt host and client:

```sh
LEAN_PATH="$MATHLIB_LEAN_PATH" LF_HB_MATHLIB=1 LF_JOBS=2 nice -n 10 python3 tests/test_index_heartbeats.py
LEAN_PATH="$MATHLIB_LEAN_PATH" nice -n 10 "$LEAN" tests/data/hbprobe-mathlib.lean
```

The optional test runs that exact probe against stock and compares all four deltas on three server
checks. Readings are paired by source position so asynchronous message arrival cannot mix tactics.
`LF_HB_TOL` and `LF_HB_RW_TOL` retain their existing overrides. No runtime archives are modified.
