# Lean inside the Rust process: start-up, threading rules, locks, measurements

Pinned: Lean v4.33.1 (819816b2), source paths below are relative to `lean4/src` of that commit.
Everything here was measured on Linux x86-64 in the shared 4-core container (load average 6 to 11 from
other work during every run); nothing was run on macOS. Commands are given with each number; `S` is a
private build directory (`LF_BUILD=$S lean/build.sh`, then `LF_ENGINE_OBJ_DIR=$S cargo build -j 2 --release`).

## 1. What a host has to do

```rust
let rt = lf_lean::runtime::start(RuntimeConfig { task_workers: 4, ..Default::default() })?;
let engine = EmbeddedEngine::new(Some(store_dir))?;        // implements lf_core::Engine
```

Before `runtime::start`:
- **fd 2 must never block.** Lean writes to the process's stderr from checks (`IO.eprintln`, `dbg_trace`,
  panic messages). Point fd 2 at a file or /dev/null; a pipe nobody drains stops a check when it is full.
- **fd 1 and fd 0 are taken** (`capture_stdio`, on by default): fd 1 becomes an unlinked file used as a byte
  counter (section 6), fd 0 becomes /dev/null. The host's own protocol must not use them afterwards;
  `Runtime::host_stdout` / `host_stdin` are the original descriptors.
- **Environment**: `runtime::start` sets `LEANFAST_SYSROOT` (the engine's import code reads it; without it,
  it runs `lean --print-prefix`). It calls `set_var`, so start the runtime before other threads read the
  environment. Every `LEAN_*` variable the server process has (other than `LEAN_PATH`, `LEAN_SYSROOT`,
  `LEAN_NUM_THREADS`) must equal the client's, or the check is declined: start the server with the
  environment the clients have.
- **Signals**: `EmbeddedEngine::new` installs a handler for SIGUSR2 (the stop signal); the host must not use
  it. Check threads unblock SIGUSR2 themselves and otherwise inherit the caller's mask; Lean's pool threads
  inherit the mask of whichever thread made the pool grow. Lean's runtime installs a SIGSEGV handler for
  stack-overflow reports (runtime/stack_overflow.cpp:101-113); it needs an alternate signal stack that only
  threads created by Lean set up, so on a check thread a real overflow is a plain crash (section 6).
- **Stacks**: none needed from the host. `Engine::check` only waits; the check runs on a thread the engine
  creates with Lean's stack size (1 GiB of address space, committed on touch).
- **Linking**: the host crate's build script must add the run-time path itself (link arguments do not
  propagate from a dependency): `println!("cargo:rustc-link-arg=-Wl,-rpath,{}", env::var("DEP_LFENGINE_LEAN_LIB_DIR")?)`.

Recommended for 4 concurrent checks and 4 to 5 task workers: `RuntimeConfig { task_workers: 4 (or 5),
thread_stack: default, capture_stdio: true }`, `KillPolicy::default()` (`Park`, careful, no grace: the
server's own grace period ends in `Engine::kill`). Threads then present: one per running check, the task
workers, three that never run (`lean-init`, `lean-probe`, libuv's loop), `lean-memory` (wakes every 200 ms
while checks run, every 2 s otherwise), plus what Lean adds on demand: a
thread per `dedicated` task and one extra worker for every worker blocked in a wait (object.cpp:1037), so
the worker count is a target, not a cap.

What `EmbeddedEngine` implements of `lf_core::Engine`:
- `check`: honours `file_name`, `contents`, `main_module`, `cwd`, `env["LEAN_PATH"]`; a decline is
  `fallback = true` with the reason under `"declined"` in `stats_json`. `stats_json` is the engine's
  `Stats` with the header pass folded in (`Leanfast.Export.mergeHeaderStats`): `headerMs` (that pass, wall
  time), `importMs`, `importWaitMs` (in `Leanfast.Image`'s queue of full imports), `headerSrc`, `lockWaitMs`
  (waiting for another check's load of the same header), and `top` (the five slowest commands),
  `lintersRegistered`.
- `kill(id)`: implemented, does not block. It makes the pending `check` call stop its check thread; that
  call returns a decline within about 0.5 s (section 5 says what "stop" can and cannot do).
- `check_memory`: the engine's estimate for a running check, at most 200 ms old (`Leanfast.Engine.checkMemory`):
  the states it has added plus what the process has grown by since the oldest of its commands that still
  runs was started. Not an attribution: a check's allocations are spread over its own thread and the shared
  pool threads, and what other checks allocate meanwhile is in the figure. 0 while the imports load.
- `release_memory`: the engine lets go of the kept states no running check uses and its threads give freed
  memory back to the system. Asked for and done on the `lean-memory` thread; the call only sets a flag.
- `status_json`: the engine's own figures (`Leanfast.Engine.status`, at most 200 ms old): `memory_bytes`
  (the host's footprint, `lf_host_footprint` in src/footprint.rs: Linux RssAnon + RssShmem + VmSwap,
  macOS physical footprint, the same sums as `lf_core::platform`), `states`, `state_bytes`, `checks_running`,
  `stuck_commands` (commands of cancelled checks whose pool tasks ignored the cancel and still run: nothing
  can stop those but a restart; back to 0 when they end); and of this crate: `releases`,
  `states_released_bytes` (the engine's estimate, summed over the releases), `threads_stopped`,
  `threads_given_up`, `threads_stopped_later`, `threads_ended_later`.
- `killed_threads()` counts the threads parked, at once or later; `abandoned_threads()` the threads given
  up that are still neither parked nor ended (the `lean-reaper` thread goes on trying, section 5).
- `dependency_fingerprint`: not implemented (`None`); the engine computes it inside `check`.

Watchdog: `healthy(timeout)` walks the task manager (mutex and condition variable, by resolving a promise),
the engine's two shared cells and the loader lock. **False is proof of a deadlock; true is not proof of
health**: it missed 10 of 13 hung processes in the blind-kill run and both hangs of the careful run
(section 5). Gate the restart on any of: `!healthy(1 s)`; a canary check that does not come back (a
request through `Engine::check` with fresh text every time, for example `def c123 := 123` /
`#eval c123`, expected stdout `123\n`: fresh so that neither the engine's store nor the interpreter's
symbol cache answers it); `import_lock_held()` (the age of the oldest header pass in progress) beyond the
longest import you expect; a growing
`abandoned_threads()` (each is a thread still running or blocked).

## 2. Start-up sequence

`lf_shim_start` (shim/lf_shim.c) reproduces `lean_main` (util/shell.cpp) and a compiled program's `main`:

1. `lean_initialize()`: runtime, then `Init`, `Std`, `Lean` with builtin initializers, kernel, library.
2. `initialize_Leanfast_Export(1)`: the engine's own modules.
3. `Lean.initSearchPath sysroot` through `lf_init_search_path`. Not `lean_init_search_path()`
   (shell.cpp:224-226): that one derives the toolchain from the executable's location.
4. `lean_enable_initializer_execution()` (shell.cpp:322).
5. `lean_internal_set_thread_stack_size(n)`: stack of Lean's own threads (runtime/thread.cpp:74-77).
6. `lean_io_mark_end_initialization()`, then `lean_init_task_manager_using(workers)`.

It runs on a thread with a Lean-sized stack that then parks for ever, like the main thread of `lean`.
The runtime is never finalized. Compiled `IO` functions take no world argument in this version: an
exported `BaseIO α` returns `α`, an exported `IO α` returns a result object. Exported functions take all
arguments owned (`@&` is rejected on `@[export]`), so the shim increments what it only borrows.

## 3. Threading rules

- A thread that runs Lean code needs: a stack of `thread_stack + 128 KiB` (Lean assumes that size when it
  computes the limit for its stack checks, runtime/stackinfo.cpp:102-103) and one call of
  `lf_shim_thread_enter` (`lean::save_stack_info(false)`; `lean_initialize_thread` does nothing). Cost of
  the whole path around the engine (thread creation, the header pass (section 4), conversions, and in the
  test driver a second thread that derives the module name): caller-side median 26.6 ms against the
  engine's own 22 ms for a 4-command file checked 40 times, so about 4 to 5 ms per check under load.
- An object that more than one thread touches must be marked with `lean_mark_mt` first (the engine, the
  cancel token); otherwise its reference count is updated without atomics.
- One fresh thread per check, never reused: the heartbeat counter (runtime/interrupt.cpp `g_heartbeat`),
  the kernel's cancel token (`g_cancel_tk`), `IO.setStdout` redirections and the working directory are
  per thread and start clean.
- **Full imports are not thread-safe**: `importingRef` / `runInitializersRef`
  (Lean/ImportingFlag.lean:14-16, cleared after every import), `interpretedModInits`
  (Lean/Compiler/InitAttr.lean:48,178-180) and the interpreter's `g_init_globals`
  (library/ir_interpreter.cpp:209, read at 887, written at 1139 without any lock) are written while
  initializers run. `Leanfast.Image` runs full imports (and image loads) one at a time, on a dedicated
  thread of its own (`importTail`); the walk over the module files, a header the process holds and a
  derivation from a loaded state run beside them. The search path is an argument (`searchPathRef`,
  Lean/Util/Path.lean:83, is not read). Elaboration of other checks is not held back by any of this:
  what initializers register meanwhile is handled by the engine (`lintersGrew`, foreign names).
- Cancellation: `CancelToken::on_cancel` sets a Lean `IO.CancelToken` created per check
  (`lf_shim_cancel_set`: one promise resolution, 10 to 140 µs measured, callable from any thread).

## 4. Locks a check thread can hold

Ours:

1. **Header loads, per header** (`Engine.loading`, Engine.lean): a check that needs a header (import
   set and fingerprint of its files) that another check is loading waits for that load, then finds
   it in the engine's header cache. Checks of different headers do not wait for each other here. The
   embedded engine checks the file's header alone first (src/engine.rs `check_body`), with the thread
   unkillable, so no thread is stopped while it loads; the real check then can be stopped. A header
   that produced any output is not cached, so that check imports again and stays unkillable to its
   end. A wait ends when the check is cancelled. `HEADER_PASSES` (src/engine.rs) records when each
   header pass started, for `import_lock_held()`; it is not a lock. Inside `Leanfast.Image` full
   imports take turns on a thread of their own (`importTail`), and so do walks that map module files
   (`walkTail`); a check thread only waits for those.
2. Nothing else: results travel through atomics, `Engine::kill` uses a lock-free table.

Inside Lean and libc (file:line in the pinned source):

| # | Lock or structure | Where | Held while |
|---|---|---|---|
| 3 | task manager `m_mutex`, condition variables | runtime/object.cpp:759, 767-769 | spawning, waiting (`wait_for` 1025), resolving (`resolve_core` 927 calls `notify_all` at 935 with the mutex held) |
| 4 | `IO.Ref` on a shared reference: the value is swapped out and other threads spin until it is put back | runtime/io.cpp:1450 (get), 1477 (take), 1495 (set), 1514 (swap) | all of `ST.Ref.modify`, including the user function |
| 5 | interpreter symbol cache, a `shared_mutex` | library/ir_interpreter.cpp:378, 832 (shared), 840 (exclusive) | every first call of a function per `#eval` |
| 6 | once cells and thunks (spin on an atomic) | runtime/object.cpp:2872-2887, 540 | initialisation of a constant or thunk |
| 7 | external class table | runtime/object.cpp:2849-2852 | registering an external class |
| 8 | cumulative timing table | library/time_task.cpp:15, 22 | end of a timed task (profiler on) |
| 9 | timer | util/timer.h:19 | `Std` timers |
| 10 | libuv loop mutex (recursive) | runtime/uv/event_loop.cpp:60-71 | any `Std.Internal.UV` call |
| 11 | Lean-level `BaseMutex`, `Condvar` | runtime/mutex.cpp:29, 58 | whatever Lean code locks |
| 12 | glibc: malloc arenas (C++ `new` in the runtime goes to libc malloc; Lean objects use mimalloc's per-thread heaps), stdio stream locks, the loader lock (`dlopen`, and C++ exception unwinding through `dl_iterate_phdr`), condition-variable internals | libc | inside libc |
| 13 | mimalloc heap of the thread | libleanshared | not a lock: a thread stopped inside it leaves its own heap inconsistent |

## 5. Kill ladder: what works, measured

**(i) Cooperative.** `python3 exp/cancel.py` (cancel 2 s after start; latency = cancel call to return
of the check; three runs each):

| Where the check sits | Engine at 7f62a26 | With cancel forwarded to tasks (below) |
|---|---|---|
| elaboration on the check thread (`simp`, `example`) | 40 / 48 / 39 ms | 30 / 41 / 26 ms |
| `decide` (Meta-level reduction) | 124 / 177 / 128 ms | 57 / 115 / 102 ms |
| theorem body (elaborated in a task) | never (15 s limit) | 48 / 43 / 26 ms; after 10 s of running 74 / 114 / 97 ms |
| C++ kernel (`decide +kernel`) | never | 577 / 542 / 793 ms; after 10 s of running 1670 / 2244 / 1652 ms |
| interpreter loop in `#eval` | never | never |
| one long call into compiled code; walk of a shared term as a tree; `IO.sleep` | never | never |

- Theorem bodies and kernel checks run in snapshot tasks that carry **their own** cancel tokens
  (Lean/AddDecl.lean, `Elab.async`); the engine cancels only the tasks of the command it is in when
  the cancel arrives. The right-hand column is the engine with three lines added in `Engine.pass` after
  `doElab`: `let pending := s.snapshotTasks; cancelTk.onSet do for t in pending do t.cancelRec`
  (built in a scratch copy of the engine as it was an hour before 7f62a26, not committed: the file is
  not ours). The last three rows were measured on that same earlier engine.
- The kernel polls the token at every `infer`/`whnf`/`is_def_eq` step (kernel/type_checker.cpp:330, 470,
  1173; runtime/interrupt.cpp `check_interrupted`), reached through `scope_cancel_tk`
  (kernel/environment.cpp:291). Its latency grows with how long it has run, which fits the cost of
  freeing the type checker's caches on the way out; this was not profiled.
- The interpreter never looks at a token: `check_system("interpreter")` is called without
  `do_check_interrupted` (library/ir_interpreter.cpp:627-629, runtime/interrupt.cpp:108-115).

**(ii) Force-stop one thread.** What `Engine::kill` does (`KillMode::Park`, careful): signal the check
thread; in the handler, refuse unless the interrupted instruction is in the main program or
libleanshared (so not inside libc); hold the thread there while the probe of section 1 runs on another
thread; if the probe comes back, leave the thread parked for ever, otherwise resume it and try again
1 ms later, for at most 0.5 s; then give up ("abandoned": the call returns). The thread is handed to the
`lean-reaper` thread, which tries the same stop every 100 ms (500 ms for the signal, 500 ms for the probe)
until the thread is parked or has ended: a thread that was asleep or waiting when the caller gave up is
stopped as soon as it computes again (`python3 exp/reap.py`: an `#eval` that sleeps 3 s and then loops was
abandoned after 398 refused tries and parked by the reaper; CPU in the following second 0 ms).

- Works for the computing cases: interpreter loop, long compiled call, term walk are stopped 0.3 to 6 ms
  after the signal (`cancel.py`, forced phase, 9 stops each mode, next check correct every time).
- Cannot stop a thread blocked in libc (waiting for its tasks, `IO.sleep`): always abandoned. Stopping
  the check thread does not stop the check's tasks either: after three "killed" `decide +kernel` checks
  the process grew from 481 MB to 984-1331 MB because the kernel kept running in the pool. Pool threads
  cannot be stopped: a task has no owner, the worker count is never corrected (object.cpp:761-762,
  855-869), and whoever waits for the task waits for ever.
- A parked thread leaks its stack pages, its heap and every object it owned.
- **It is not safe.** `python3 exp/kill.py` (kill at a random instant in the first 1.5 s, no cancel first,
  eight workloads, then probe and a follow-up check): careful mode, 5 runs, 380 rounds: 315 stopped, 64
  abandoned, **2 processes hung**. One was captured with gdb: the parked thread was inside
  `ir::interpreter::lookup_symbol` holding lock 5 shared; the next thread that needed it exclusively
  queued behind it, and every later `#eval` in the process queued behind that one. The probe does not see
  lock 5 (it is not reachable from outside), nor locks 4 on other references, 6 to 11.
  Blind mode (stop at the first instruction): 60 rounds, 50 stopped, **13 processes hung**. An earlier
  blind stop of a check waiting for its tasks hung the process at the next cancel; the explanation (the
  thread was inside `pthread_cond_wait`, and `notify_all` at object.cpp:935 then blocks with `m_mutex`
  held) comes from reading the code, not from a debugger.
- Other mechanisms tried: `pthread_exit` from the handler and asynchronous `pthread_cancel` kill the whole
  process with SIGSEGV (glibc's forced unwinding meets frames it cannot unwind); `KillMode::Escape`
  (`longjmp` to the thread's entry, then normal thread exit) frees the stack and survived 9 stops, but the
  allocator's thread-exit hook then runs on a heap that may be mid-update (row 13): experiments only.
- macOS (not run): signals and the handler logic carry over (`ucontext` program counter, image ranges from
  dyld, both written and compiled with `cargo check --target aarch64-apple-darwin` only); there is no
  asynchronous `pthread_cancel` and no forced unwinding, so those two modes do not exist there.

**(iii) Restart.** Needed whenever (ii) hangs the process or leaves runaway work in the pool; see the
watchdog paragraph in section 1.

## 6. One process, many checks: what is shared and what leaks (`python3 exp/leaks.py`)

- **Working directory**: process-wide. Each check thread leaves the shared directory
  (`unshare(CLONE_FS)`) and changes to the request's `cwd`; with that, three checks including one that
  calls `setCurrentDir` equal stock. Pool threads keep the server's directory: a relative path opened
  from a theorem body (a task) resolves against the server's directory. macOS: `pthread_chdir_np`, not
  run. If the per-thread directory cannot be set and the request's `cwd` is not the server's, the check is
  declined.
- **`LEAN_PATH`**: per check. Three concurrent checks of one file with two overlays that define the same
  module differently and with no `LEAN_PATH`, three rounds, a relative entry, and an overlay rewritten in
  place: all equal stock.
- **Other environment variables**: a checked file sees the server's (`IO.getEnv`), not the client's.
- **stdout**: a write from a task bypasses Lean's per-thread redirection and lands on fd 1. fd 1 is the
  sink; `Engine.leaked` is its offset (one `lseek`, stream unbuffered, no lock). The engine declines a
  check during which the offset moved. Attribution is impossible (pool threads have no owner), so every
  check that overlaps the write is declined too (measured: an unrelated 3 s check running at the same
  time was declined). The sink file grows by what leaks and is never truncated.
- **`exact?`, `rw?`, library suggestions**: process-wide caches of "all imported constants"
  (Lean/Meta/Tactic/LibrarySearch.lean:161, 182; Rewrites.lean:99;
  LibrarySuggestions/SymbolFrequency.lean:35). With the engine at 7f62a26: `exact?` in an `Init`-only
  file after a check with `import Lean` answers `error(lean.unknownIdentifier): Unknown constant
  Std.Time.Day.Ordinal`, exit code 1, where stock succeeds. **A wrong answer, not a decline.** The other
  order and the `rw?` cases equal stock.
- **Heartbeats**: per thread, fresh per check; the import's heartbeats are not in the count (a file that
  prints `IO.getNumHeartbeats` shows 29295 where stock shows 1114748).
- **Task pool**: one for the process. Sixteen sleeping tasks of one check on four workers made an unrelated
  0.1 s check take 15.6 s.
- **`IO.Process.exit`**: on Linux x86-64 the shim's `exit` and `_Exit` make it the answer of the check that
  called it (lf_shim.c; docs/differences.md). Elsewhere it exits the server.
- **Stack overflow, `abort`** (engine.rs `fatal`): on a check thread inside its killable window (after the
  header), at a place in Lean's code, a stack overflow (SIGSEGV in the thread's 1 MiB guard, handled on a
  64 KiB alternate stack) or an `abort` (the shim exports it: libc++abi's terminate, as for the
  interpreter's uncaught "deep recursion") stops the thread; when the probe answers, it escapes and the
  check is answered as stock ends: no stdout, death by SIGABRT (code -6; stats `aborted`, `abortedAt`).
  Linux only. Elsewhere (a pool worker, a theorem's proof, an isolated check, the header) it is still
  fatal for everyone: the server's crash journal names the check (rust/leanfastd/src/crashlog.rs). So is
  an out-of-memory kill.

## 7. Linking

Linux (done by build.rs): the shim is compiled by `bin/leanc -c`; shim and every `Leanfast/*.o` go into
`liblfengine.a` with `bin/llvm-ar`; the crate links `leanshared` dynamically plus `m`, `dl`, `pthread`.
No system C compiler is involved; cargo's linker driver (`cc`) is. libleanshared carries its own libc++
and LLVM libunwind and exports `_Unwind_*`; it precedes libgcc_s in the binary, so Rust panics unwind
through it (a panic was not exercised).

macOS Apple Silicon (written from the toolchain's build files, not run):
- Flags come from `Lean.Compiler.FFI.getLinkerFlags (linkStatic := false)` and `getInternalLinkerFlags`,
  evaluated with the Mac toolchain's `lean --run`. On Linux they are `-L <root>/lib/lean ... -lgmp -luv
  -lpthread -ldl -lrt -lm` and `--sysroot <root> -L <root>/lib ... -fuse-ld=lld`; the internal ones exist
  only to link with the bundled clang and are not needed when cargo's linker is Apple's.
- Expected link line: `-L <root>/lib/lean -lleanshared` (build.rs emits it; on macOS, as on Linux,
  `libInit_shared` and `libleanshared_1/_2` are empty) and `-Wl,-rpath,<root>/lib/lean`. The dylib's
  install name is `@rpath/libleanshared.dylib`. C++ runtime: the system's libc++.
- Lean is built with `-ftls-model=initial-exec`: libleanshared must be a load-time dependency of the
  binary, not `dlopen`ed.
- The Mac needs: the pinned Lean toolchain, Rust, and Xcode Command Line Tools for cargo's linker.
- Unknown until tried: whether `leanc -c` on the Mac needs the SDK path for the shim (it includes only
  `<lean/lean.h>`); the dyld text-range code; `pthread_chdir_np`; the 1 GiB thread stacks (address space
  only, but untested there); the `__stdoutp` name used for the unbuffered stream.

## 8. Does one process with threads hold up (item 4)

`cd exp && LF_ENGINE=$S/lfengine python3 bench.py --reps 3 --ns 1,2,4 partial_fixpoint_aeneas2.lean
sym_arith_reify.lean grind_field_panic.lean tactic_config.lean` (four different files from tests/elab,
all `import Lean`, 1.2 to 3 s each in stock), run twice; second run, load average 9 to 11:

| N at once | wall | sum of the same checks alone | CPU | sum of CPU alone | outputs |
|---|---|---|---|---|---|
| 1 | 3264 ms | 4447 ms | 2744 ms | 3044 ms | = sequential = stock |
| 2 | 4523 ms | 6890 ms | 4724 ms | 4533 ms (+4 %) | = sequential = stock |
| 4 | 6319 ms | 11060 ms | 7717 ms | 7406 ms (+4 %) | = sequential = stock |

First run (older engine, load 5 to 10): CPU +0 % at N = 2, +7 % at N = 4. The wall column is not a
scaling figure: four cores shared with other jobs. What the CPU column says is that running four checks
at once costs 4 to 7 % more CPU than running them one after another.

Memory, started fresh for each row (peak, MB):

| N | one process: RSS / PSS / anonymous | N `lfengine check` processes, summed: RSS / PSS / anonymous |
|---|---|---|
| 1 | 1602 / 1145 / 131 | 1608 / 1170 / 150 |
| 2 | 1624 / 1275 / 139 | 3193 / 1473 / 266 |
| 4 | 1673 / 1342 / 164 | 6383 / 1618 / 507 |

`import Lean` is 1553 MB resident, of which 1457 MB are the mapped `.olean` files, shared between
processes by the page cache anyway; the saving of one process is in anonymous memory (164 against
507 MB at N = 4) and in importing once (0.97 to 1.6 s per process here).
