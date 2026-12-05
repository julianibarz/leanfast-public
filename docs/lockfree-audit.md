# Lock-free audit: shared writes on the paths of a check

Status: 2026-11-29, origin/master 502f6e9. This is a reading audit. The small container this was
written on (4 cores, shared, load above 10) ran no benchmarks. Each statement carries a tag:
**[R]** read from code, **[M]** measured, **[I]** inferred. The only measurements are one compile of
`embed/shim/lf_shim.c` with `leanc -c` (it succeeds after the fix in d2500f7) and
`readelf -d lib/lean/libleanshared.so` (it shows `FLAGS SYMBOLIC STATIC_TLS`).

The owner's rule covers more than locks. It also covers every contended shared write on a hot path:
atomic reference counts on shared objects, shared counters, shared queues, and an `IO.Ref` that is
"taken". Runtime file references are to the pinned Lean source, /home/claude/leanprover/lean4 at
819816b. That is the toolchain's commit, so these files are the ones compiled into
`libleanshared.so`.

## Two runtime facts that the rest of this document relies on

1. **A `get` on a shared `IO.Ref` is a small spin lock plus a shared write.** [R] See
   `src/runtime/io.cpp:1450-1475`. A ref is treated as multi-threaded (MT) when it is marked MT *or
   persistent*, and every `initialize`/`builtin_initialize` ref is persistent. For such a ref,
   `get` does three things:
   - it swaps `nullptr` into the slot, and other readers spin meanwhile;
   - it increments the value's count, an atomic RMW unless the value is persistent (rc 0);
   - it swaps the value back.

   `take` (used by `modify` and `modifyGet`) leaves `nullptr` in the slot until the `set`. Every
   reader spins, with no yield, for the whole time `f` runs. `set` and `swap` first run `mark_mt`
   over the new value: a graph walk (object.cpp:663) that stops only at objects that are already MT
   or persistent.
2. **An MT object is never updated in place.** [R] See `lean.h:704`:
   `lean_is_exclusive(o)` is `false` for any object that is not single-threaded. So
   `HashMap.insert`, `erase` and `Array.push`/`set` on an MT value always copy the outer array.
   `lean_copy_expand_array` increments every element, and on MT elements those are atomic. A
   `modify (·.insert k v)` on a shared `HashMap` therefore costs O(number of buckets), and the
   whole cost falls inside the `take`.

   The count increments themselves are inline in `lean.h:627` (`lean_inc_ref_n`) and compiled into
   every Lean object file, `libleanshared` included. The only lever on them is the object's state:
   - single-threaded: plain add;
   - MT: atomic RMW on the object's header line;
   - persistent or compacted region (rc 0): nothing is written.

`libleanshared.so` is linked `-Bsymbolic` [M, readelf]. A runtime function such as
`lean_st_ref_get` therefore cannot be replaced by interposition for calls made inside Lean core.
Changing the runtime means building a patched `libleanshared` (or the static `libleancpp.a`, which
the toolchain also ships) from the pinned source.

## Ranked table (worst first, by expected cost at 16 concurrent checks)

Costs are [I] unless marked. "Measure" points to the last section.

| # | Where | What | Touched | Class | Expected cost at 16 checks | Fix (size) |
|---|---|---|---|---|---|---|
| 1 | runtime `object.cpp:758-1100` `task_manager::m_mutex` + `m_task_finished_cv` | Process-wide mutex and condvar | Every task spawn, map, bind, promise resolve, `Task.get`, `IO.wait`/`waitAny`, `IO.hasFinished` on an unfinished task, **and every free of a task object** (`object.cpp:415` → `deactivate_task`, which locks even for a finished or `Task.pure` task). The engine adds about 6 tasks per elaborated command (`Engine.finish` and `settled`, Engine.lean:1353-1393, 1726) | **HOT** | `resolve_core` runs `mark_mt(v)` *while holding the lock*, then calls `notify_all()`. Each task end therefore wakes every thread of every check that is blocked in `Task.get`/`waitAny`, and each of them retakes the mutex. The queue order part is cause (1), worked on in `scaling` | Runtime patch (each a few lines in object.cpp, but a rebuilt libleanshared): mark_mt outside the lock; wake per task instead of `notify_all`; free finished tasks without the lock; lock-free `hasFinished`. Engine side, no runtime change: fewer tasks per command, no polling (#6) |
| 2 | Engine.lean:1728 `states.modify (·.insert …)`; readers at 1617 (`(← e.states.get)[skey]?`, every replayed command), 1763 and 1784 (`trimStates`), 1810 (`status`) | `IO.Ref (HashMap Hash StateEntry)`, up to 50,000 entries, MT | Insert: once per command that changes the environment (in a task). Get: once per replayed command. Trim: at the end of every check that elaborated anything | **HOT** | Each insert copies the bucket array (65,536 buckets at 50k states) with an atomic increment per bucket, then runs `mark_mt` over the new state, all inside the `take`. Probably 0.3 to 5 ms per insert, a cold cache miss per bucket node [I]. Meanwhile every replay of every check spins. `trimStates` erases k states as k full copies inside one `take`, after reading all 50k `en.used` refs, on the check thread before it answers | A fixed table of per-slot refs (lock-free probe, no copying, about 80 lines of Lean), or 256 shards as a first step (about 20 lines). Trimming owned by one thread (the memory thread), triggered by an atomic byte total |
| 3 | Image.lean:1946 (`hold`, `Config.freeable`), Engine.lean:1918-1921 (`e.headers.modify`), 1728 (stored states), lf_shim.c:116 | Data that all checks read, counted atomically | Every reference an elaborator, Meta or kernel step takes to header or stored-state objects (per term and per step) | **HOT** | Header environment heap parts (constant map, extension states built by `finalizeImport`: simp and instance trees, …): cause (2), in `scaling`. **Beyond that**: (a) the header `Command.State` outside `env` (scopes, `Options`, …), made MT by `e.headers.modify`; (b) every stored per-command state, made MT by #2's `set`, which other checks resume from. With several agents checking versions of one file, (b) is shared hot data; (c) the `Engine` object, captured by several closures per command. Fixed in d2500f7 | (c) done. (a) mark the header `Command.State` persistent when it is shared and its env is (one line, with freeable off). (b) promote states used by a second check into a compacted region, uncounted and unmapped when unused (large). Persistent memory is bounded below |
| 4 | Lean core and engine globals read per command (list in §4) | `IO.Ref` gets on persistent refs whose values are MT | Per command (linters ×3, `registrations` in every command's `finish` task, `IO.stdGenRef` ×2), per CoreM run (`inheritedTraceOptions`), per declaration (`envLinterOptionsRef`, `compileDeclsRef`), per `simp`/unfold (`getEqnsFnsRef`) | **HOT** | Each read is 2 contended swaps on one line shared by all checks, plus an atomic increment and decrement of a shared value. The swaps cost about 100-300 ns each when 16 cores contend [I]. Small per read, but it is a spin lock that all checks take | At start-up, single-threaded, `markPersistent` the values of these refs (15 lines, Engine.new): no more value counting. The swap pair remains without a runtime patch (a `get` of a persistent value could be one atomic load) |
| 5 | Engine.lean:1981-1984 `collectThread true` + `sweepHeaps`; engine.rs:906 `lf_shim_collect_thread` | Forced `mi_collect(true)` on the check thread (twice), then up to 256 tasks at `prio := .max` in the shared pool queue, polled with `IO.sleep 1` and `IO.hasFinished` (which locks #1) | At the end of every check that elaborated or imported anything; at most one sweep at a time, restarted when asked again | **HOT** (process-wide side effects) | Forced purges return memory with `madvise`/decommit. Each one sends TLB-shootdown IPIs to every core that runs a thread of the process, interrupting all 16 checks. The sweep tasks jump the queue ahead of every check's proof tasks | Sweep only when no check runs, or on memory pressure (`release_memory` already exists); drop the forced collect on the check thread; let mimalloc's purge delay act. About 10 lines |
| 6 | Engine.lean:1398-1407 `waitUnlessStopped`, 1548-1554 `IO.hasFinished` per command, 804-817 `sweepHeaps` | Polling a task with `IO.hasFinished` (takes #1's mutex while the task is unfinished) and `IO.sleep 5`/`1` loops | Per command; per cancelled pass; per sweep task | **HOT** (feeds #1) | One lock round per call; the sleep loops add up to 5 ms latency | Wait on the task itself (`IO.wait`); keep a `hasFinished` only where the answer is about to be true |
| 7 | lf_shim.c `lf_host_stdout_leaked` (`lseek(1,0,SEEK_CUR)`), called by `e.leaked` at Engine.lean:1641, 1367, 1846, 1985 | Kernel `f_pos_lock` mutex (fdget_pos takes it in a multi-threaded process) plus atomics on `file->f_count` | 2 per elaborated command, 2 per check | **HOT** (cheap, but a sleeping kernel mutex shared by all checks) | Under 1 µs uncontended; a sleep and wake when contended | fd 1 as a pipe drained by one host thread that adds to an atomic; `leaked` becomes one load (about 40 lines). The comment "one lock-free lseek" is wrong on Linux |
| 8 | Engine.lean:1561 `memoryNow` (20 ms cache per check); footprint.rs (`/proc/self/status`); the memory thread every 200 ms per check (`checkMemory`) | `open`/`read`/`close` of `/proc/self/status`: fd table lock, `sighand->siglock`, a 16 KB render | Up to 50/s per check, so about 800/s at 16 checks | WARM-HOT | About 10-30 µs each [I], about 2% of one core in total, plus fd-table and siglock traffic | One sampler thread publishes the footprint into an atomic every 20 ms; checks read the atomic (about 30 lines) |
| 9 | Engine.lean:1101 doElab, 1287-1288, 613-626, 1042 | Engine globals `specSlots`, `firstCommands`, `onceSeq` (`modify`: copies the array, mark_mt) | Per `decide` command (`specSlots` ×3), per check (`firstCommands`), per run of a once-per-file linter (`firstCommands.get`, `onceSeq.modifyGet`) | WARM-HOT | Small arrays: about 1 µs per modify | Per-check ownership: pass the check's slot through `Core.Context`/the file map instead of a global table (medium) |
| 10 | Engine.lean:1562, 1729, 1534-1558, 1649 | Per-check refs made MT (`meter.base`, `meter.states`, `running`, `aborted`), reachable from `e.meters` or the cancel callback | Per command | WARM (not shared between checks) | Atomic, but uncontended except against the memory thread every 200 ms | Leave; or keep meters out of a shared array (see #12) |
| 11 | `IO.CancelToken.isSet` (Init/System/CancelToken.lean:86) via `Core.checkInterrupted` (CoreM.lean:463) | Ref `get` on the check's token: 2 swaps | Every `withIncRecDepth` (whnf, isDefEq, inferType, …): millions per check | HOT per check, not between checks | Stock pays the same. Contended only among the threads of one check | Runtime patch: a `get` whose value is a scalar can be a single atomic load (3 lines in io.cpp) |
| 12 | Engine.lean:1946-1948, 1975-1977, 1824 | `e.checks.modifyGet`, `e.meters.modify` (push, filter) | Twice per check, once per forgotten check | WARM | About 1 µs | Fine. Could be an atomic counter plus the embed `Registry` pattern |
| 13 | Engine.lean:1863-1868, 1875, 1890, 1921-1927, 1828-1831; Image.lean:563-565 | `e.deps.changed`, `e.headers`, `e.fronts`, `e.loading`, `e.foreign`, `Image.interpretedInits` (2 gets plus a fold over a NameSet) | A few times per check | WARM | Microseconds | Fine; see #4 for the value counting |
| 14 | Engine.lean:397-431 `DepCache.statics`/`files` | `HashMap` refs; `files.get` per mutable module per fingerprint (twice per header load), `modify` only for files not yet settled | Per check × mutable modules | WARM | 100s of contended gets per check when many modules come from mutable roots | Fine once #4 is done; better: the Rust `roots` table already answers this lock-free |
| 15 | Image.lean:1909-1923, 1959 (`heapRef`), 130-284 (`cacheRef`, `cacheStatsRef`), 150-172 (`loadingRef`), 2095-2171 (`derivingRef`), 1775-1804 (`importTail`, `gateRef`), 2481-2526 (release) | Image's tables and the import turn | Per header load (a miss in `e.headers`), per release | WARM / COLD | The import turn deliberately serializes full imports (initializers are process-wide). `cacheRef.modify` copies a map with one entry per module (thousands) per load | Fine for now: off the per-command path |
| 16 | embed/src/engine.rs:303-308, 368 (`Memory.watched`, `given_up`, `engine_status`, `Reaper.queue`) | `std::sync::Mutex` (4) | Per check (push/retain), per scheduler memory poll per check (`check_memory`: lock + linear find), memory thread every 200 ms | WARM | Held for less than 1 µs (clone of a Vec of ≤ 16 `Arc`s). Never held by a Lean check thread. Not listed in `rust/LOCKS.md` (that file covers `rust/` only) | Replace with the existing `Registry`/`Stack` patterns (about 60 lines), or list them |
| 17 | engine.rs:128-143 `HEADER_PASSES`, 166-217 `Registry`; leanfastd watchdog.rs:146-172 | Fixed tables of atomic slots, CAS scan from 0 | Per check | WARM | Nanoseconds | Fine (lock-free) |
| 18 | engine.rs:1176 `spawn_raw`, 870-910 | A new pthread per check with a Lean-sized stack; `mi_thread_done` at exit abandons the thread's segments | Per check | WARM | `mmap`/`munmap` of the stack: `mmap_lock` in write mode and a TLB shootdown at `munmap`; walking the heap at exit costs time in proportion to its size | Keep (the design wants fresh threads). Measure it (TLB count, §7); a small pool of reused stacks is the cheaper half if it shows up |
| 19 | Engine.lean:1604, 1388-1389 (`store.get?`, `store.putFacts`/`put`) | Files: `open`/`read`/`close`, temporary file + `rename` | 1 read per command; 2 writes per stored command | WARM | Kernel: fd table spinlock on open/close, the parent directory's lock on rename (256 shard directories) | Fine for now; a mapped read-only index would remove the opens |
| 20 | Rust server (`rust/leanfastd`, `rust/lf-core`) | Treiber stacks into the scheduler and writer, atomic counters, the deps memo table (seqlock slots, CAS), the helper pool (CAS on `busy`) | Per request, a few times | WARM | Lock-free today [R], as `rust/LOCKS.md` says. 16 requests in one millisecond each do a few CAS on the scheduler's stack head; the single scheduler thread then handles them in turn (its hold time is already measured in `status`) | Fine |
| 21 | runtime `library/ir_interpreter.cpp:832-840` `g_native_symbol_cache_mutex` | `std::shared_mutex` (read side on each cache miss of a new interpreter instance) | Per `evalConst` or interpreted call of an interpreter run (local `macro`, `elab`, `#eval`, interpreted initializers) | WARM | An atomic RMW on one shared lock word per miss | Runtime patch only; low priority |
| 22 | Spool poller, watchdog ticks, canary, probe (`lf_shim_probe` reads every engine ref), capacity file, verdict log, janitor, `warm.json`, quarantine file | Various | Per tick or start-up | COLD | — | Fine |

## Details and fixes

### 1. The task manager (runtime)

[R] `object.cpp`:
- `enqueue`, `resolve`, `add_dep`, `wait_for`, `wait_any`, `deactivate_task`, `cancel` and
  `get_task_state` all take the one `m_mutex`.
- `resolve_core` (line 927) calls `mark_mt(v)` with the lock held, then
  `m_task_finished_cv.notify_all()`. `wait_for` and `wait_any` all wait on that one condition
  variable.
- `lean_del_core` (line 415) calls `deactivate_task` for every task object. That function takes the
  lock before it looks at whether the task is finished (line 1052).
- `lean_io_get_task_state_core` (`IO.hasFinished`) takes the lock unless `m_imp` is already null
  (line 1300).

What this costs at 16 checks [I]: every task end in the process wakes every blocked waiter of every
check: the check threads waiting in `waitUnlessStopped`, and pool workers blocked in `Task.get` on
proof tasks. Each waiter retakes the mutex to test its predicate. The `mark_mt` walk of a task's
result, which can be a snapshot tree with an environment, runs inside the critical section.

Fixes (runtime patch, each small):
- Call `mark_mt(v)` in `run_task` before `lock.lock()`.
- Wait per task (see A9 below: striped condvars or a 32-bit futex word, not an 8-byte
  `std::atomic<object*>::wait`, which libc++ routes through one global table), and per-call
  registration for `wait_any`, so that a task end wakes only its own waiters.
- Free finished tasks without the lock: done as P0a (embed/runtime/lean-819816b-p0a-task-free.patch).
  **Correction:** this list first said "test `m_value` before locking". That is unsound in stock
  order (review A1): the resolver stores `m_value` and only then clears `m_imp`, so an owner that
  sees the value can free `t` before the resolver's exchange writes into it. P0a keeps the stock
  order and keys the unlocked free on `m_imp == nullptr` (acquire), since that exchange (made
  `acq_rel`) is the resolver's last access to `*t`. The two tests must never be mixed: under the
  upstream reorder (clear `m_imp`, then store `m_value`) only an `m_value` test is sound.
- Answer `hasFinished` from an acquire load of `m_imp` (P0a; the stock load is relaxed).

None of these changes what any Lean program computes, so the output stays byte-for-byte the same.

Risks:
- We ship our own build of `libleanshared` from the pinned source (present here), on Linux and
  macOS. That is a toolchain fork to maintain.
- The waiting protocol must be written carefully: a lost wake-up is a hang. The tests in
  `tests/elab` exercise tasks heavily.

Engine-side relief that needs no runtime change: create fewer tasks per command. `Engine.finish`
builds `own`, `upTo`, `done` and an `ownEnd` map; `settled` adds a bind and a map per command. They
can be merged into one task per command that does the store write and chains to its predecessor.
Also replace polling (#6) with waits.

### 2. `Engine.states`

[R] Line 1728 runs in a task per command that changes the environment:
`states.modify (·.insert skey {…})`. That expands to `take` (every reader now spins), then
`HashMap.insert` on an MT map. By fact 2 this copies the bucket array and increments every bucket's
list node atomically. Then `set` runs `mark_mt` over the new map: it allocates a new bucket array
and visits all its elements, plus the new `Command.State`'s private parts. At the end, `dec` of the
old map frees the old bucket array, which decrements every element again, on the thread that
drops it last.

Readers:
- every replayed command (`(← e.states.get)[skey]?`, line 1617, plus `en.used.set`);
- `trimStates` at every check end: a full iteration with one `en.used.get` per entry (50k ref
  reads), then `modify` with `drop.foldl (·.erase ·)`, one full copy per erased entry;
- `Engine.status` every 200 ms (a fold over the whole map, which increments and decrements entries
  atomically).

[I] At 50k entries a bucket array has 65,536 slots. Copying it with a cold cache line per node is
in the millisecond range, and the benchmark fills this table during its warm-up. The table's size
is in `status` (`states`).

Fix A, first step (about 20 lines): `states : Array (IO.Ref (HashMap Hash StateEntry))` with 256
shards picked by a byte of the key. Copies shrink 256 times and readers of other shards never spin.

Fix B, lock-free (about 80 lines, pure Lean):
- a fixed open-addressing table `Array (IO.Ref (Option StateEntry))` of 131,072 slots, made at
  `Engine.new` and marked persistent (about 3 MB: the array plus 16 B per ref object);
- an insert probes for an empty slot and claims it with `modifyGet` on that slot alone (a take of
  one tiny ref);
- a lookup probes with `get` on single slots;
- nothing is ever copied.

`trimStates` moves to the memory thread, which then owns deletion. It runs when an atomic byte
total (per-check sums added once per check) passes the budget. Deletion leaves a tombstone. The
check thread no longer trims before answering.

Risks: the slot count bounds the number of states (it already is: `maxStates` 50,000), and
tombstones need an occasional rebuild by the owner thread.

### 3. Shared data that is counted

- [R] With `Config.freeable` true (the default), `hold` marks a heap-imported or derived header
  environment MT (Image.lean:1946). Cause (2), in `scaling`.
- [R] Headers served from an image are `li.payload.env` read from a compacted region; I take region
  objects to be uncounted (rc 0) [I]. What is built on top of them per process is heap MT:
  `padExtensions`, `Command.mkState` at Engine.lean:1910, `ownImportRealizations`.
- [R] `e.headers.modify (·.insert ident entry)` marks the whole `HeaderEntry` MT: its `state` holds
  `scopes` (with `Options`), `messages`, `infoState`, and so on. Every check starts from that
  object, and `scope.opts` is read per command.
- [R] Every published per-command state is MT (fact 1, via #2's `set`). When check B resumes from a
  state that check A made, B's elaboration counts A's objects atomically. So do all other checks of
  versions of the same file. Kernel and Meta steps on constants of earlier commands of the same file
  take and drop references to those objects.
- [R, fixed in d2500f7] The `Engine` object was marked MT in `lf_shim_engine_new`. It is captured by
  several closures per command (`Engine.finish`) and holds `opts`, which goes into every check's
  `Reporter`. It is now marked persistent, before any other thread sees it. Its refs stay
  thread-safe, because the runtime treats a persistent ref as MT. Not run: the change compiles with
  `leanc -c`; the Rust and engine test suites were not run here.

Fixes:
- **Header state.** With `freeable` off, mark `HeaderEntry.state` persistent before it is inserted
  (one line at Engine.lean:1919). With `freeable` on, the cure is the next point.
- **Read-only shared data in a region.** Every header state is served from its image, a compacted
  region, which is uncounted. The image is unmapped when no check uses it. Use is counted per check
  at check start and end (WARM, one atomic each), never per reference.
- **Stored states that become shared.** Promote a state into a compacted region on its second use by
  another check (large: a region write is milliseconds and must run off the check thread).

Memory that can then never be reclaimed:
- the heap part of each persistent header state. `hold` estimates it as tables plus 400 B per
  constant for a full import (17.6 MB measured for `import Lean` per the code comment; a full
  Mathlib header would be of the order of 200 MB [I]) and 17-37 MB per derived state;
- the old values of global refs that are replaced after being made persistent (#4): a few per
  import.

Bound: cap the number of persistent (non-region) header states per process. When the cap is
reached, serve new headers from images only. The supervisor's idle restart
(`memory_idle_restart_gb`) remains the backstop.

### 4. Global refs read per command

[R] Per command or finer, by Lean core:

| Ref | Where it is read | How often |
|---|---|---|
| `Elab.Command.lintersRef` | Elab/Command.lean:115, 254 | per command |
| `inheritedTraceOptions` | CoreM.lean:293 | per CoreM run, so several per command (CoreM caches it for the rest of the run) |
| `builtinIncrementalElabs` | Elab/Term.lean:61 | per elaborator choice |
| `builtinSyntaxNodeKindSetRef` | Elab/Command.lean:628 | per command |
| `envLinterOptionsRef` | AddDecl.lean:40 | per declaration |
| `compileDeclsRef` | Compiler/LCNF/Main.lean:118 | per compile |
| `getEqnsFnsRef` | Meta/Eqns.lean:246 | per equation lookup in `simp`/`unfold` |
| `simpExtensionMapRef` | Meta/Tactic/Simp | per custom simp set lookup |
| `scopedEnvExtensionsRef` | ScopedEnvExtension.lean:238-249 | per `namespace`/`section`/`open` |
| `IO.stdGenRef` | Init/Data/Random.lean:124 | per `IO.rand` |

[R] By the engine:

| Ref | Where it is read | How often |
|---|---|---|
| `lintersRef`, `moduleLintersRef` | `linterCounts`, Engine.lean:1540, 1753 | per command and per pass |
| `Image.initModulesRef`, `interpretedModInits` | `registrations`, 1367 | in every command's `finish` task |
| `IO.stdGenRef` | 1636, 1356 (`get`); 1512 (`set` per pass) | per command; per pass |
| `inheritedTraceOptions` | 1446, 1661 | per command |
| `firstCommands` | wrapOnce, 625 | per linter run |
| `specSlots` | 1272 | per `decide` |
| `linterWrappers`, `moduleLinterWrappers` | | per pass |

Fix (about 15 lines in `Engine.new`, run while only the main thread exists):
`r.set (← Runtime.markPersistent (← r.get))` for these refs. From then on the value is never
counted, and the `set` of a persistent value skips `mark_mt` (`lean_mark_mt` returns at once). The
ref's swap pair remains; a runtime patch can make a `get` whose loaded value is persistent or scalar
a single acquire load (safe: such values are never freed).

Risks: `markPersistent` writes counts non-atomically, so it must never run while another thread may
hold the value. It is therefore safe only at start-up, never after a runtime import. Values that
initializers set later are MT again (correct, only slower).

### 5 and 6. Sweeps and polling

[R] Engine.lean:1981-1984, per check: `trimStates`, then `collectThread true`
(`mi_collect(force)`), then a dedicated task that runs `sweepHeaps`. `sweepHeaps` spawns up to 256
tasks at `prio := .max`. Each one polls `IO.hasFinished` up to 200 times with `IO.sleep 1`, and each
runs `mi_collect(true)` on a pool worker. The check thread then calls `lf_shim_collect_thread` again
before it exits (engine.rs:906).

[I] Under steady load a sweep runs almost all the time. A forced collect purges, so pages go back
through `madvise`, which interrupts every core that runs a thread of the process (TLB shootdown).

Fix: sweep from the memory thread only when `checks_running` is 0, or in `release_memory` under
pressure. Remove the check-end forced collect. Replace `waitUnlessStopped`'s polling with
`IO.waitAny` plus one timer task, so nothing polls. Size: about 30 lines.

Risk: idle pool threads keep what they hold until the next idle moment. The memory policy already
releases memory under pressure.

### 7. `e.leaked`

[R] `lseek(1, 0, SEEK_CUR)`. [I, Linux `fs/file.c` `fdget_pos`] In a process with more than one
thread, `fdget` takes a file reference: an atomic on `f_count`. Because the count is then above 1,
`lseek` takes `file->f_pos_lock`, a sleeping mutex shared by every caller.

Fix: point fd 1 at a pipe whose reader is a host thread that counts bytes into an atomic; `leaked`
becomes one atomic load. Or, as a stopgap, `fstat` and `st_size`: no `f_pos_lock`, but still the
`f_count` atomic.

### 8. Memory reads

[R] `memoryNow` (Engine.lean:847) reads `hostMemoryRef` (a global ref, #4), then
`lf_host_footprint`, which does open, read and close of `/proc/self/status`. That happens per check
at most every 20 ms, from the per-command loop.

Fix: one atomic `u64` written by the `lean-memory` thread, or by a 20 ms ticker, and read by checks
through an `@[extern]` load.

### 4.x Allocator (mimalloc 2.2.x inside libleanshared)

- [R] Lean allocates small objects with `mi_malloc_small` (lean.h:487, `LEAN_MIMALLOC` in
  config.h). Each thread has its own heap.
- [I] A free by a thread that does not own the page pushes onto the page's `xthread_free` with one
  CAS. This happens in the engine wherever an object dies on another thread than the one that
  allocated it:
  - task results consumed by another thread (inherent; stock has it too);
  - **stored states freed by `trimStates` on whichever check thread trims**: the states were built
    by other checks' threads, which have exited;
  - header states released by `Image` release;
  - old bucket arrays of #2 freed by the last reader;
  - `given_up` tokens freed on the memory thread.
- [I] A check thread's heap is abandoned at thread exit (`mi_thread_done`): its segments, which hold
  the states the check published, stay abandoned until another thread reclaims them while it
  allocates. In 2.2 the abandoned segments are tracked in the arena bitmaps with atomics, and
  reclaiming scans them.
- [R] `Engine.new` raises `mi_option_arena_reserve` from 1 GiB to 4 GiB (Engine.lean:936). Arena
  block claims are atomic bitmap operations; fewer, larger arenas mean fewer `mmap` calls.
- [I] Shared allocator structures that every check touches: the arena bitmaps (segment acquisition,
  per 32 MiB segment, rare); the OS calls (`mmap`, `madvise` purges). Purges take `mmap_lock` for
  reading and send TLB shootdowns, and #5 makes them frequent.

Fix: everything above that stops cross-check frees helps. Freeing states on the memory thread (#2
fix B) concentrates the cross-thread frees in one thread, away from the checks.

### Logging and stats

- [R] `specCounts.modify` (Engine.lean:1312, 1328, 1336): once per constant of a `decide` command
  (WARM). Fix: per-check counts in `Stats`, summed by the host.
- [R] `Image.cacheStatsRef.modify`: per header load. `lastStatsRef.set`: per load. WARM.
- [R] Rust: the counters are atomics updated a few times per request (`server.rs:215, 765, 727`),
  and log lines are written by the writer thread with a bare `write(2)`. No lock.

## Correctness findings (not lock-freedom, found while reading)

1. **`IO.stdGenRef` is process-wide** [R] (Init/Data/Random.lean:124).
   - Each pass sets it to `mkStdGen` (Engine.lean:1512), and each command decides whether it "drew
     random numbers" by comparing it before and after (1636, 1356).
   - With concurrent checks, one check's reset or draw makes another's `drew` true or false wrongly,
     and the numbers a file draws depend on what else runs.
   - This breaks the benchmark's determinism and can store a result that depended on a draw.
   - No small fix exists without patching `Init`: `IO.rand` reads the global, compiled into
     libleanshared. Options: serialize files that draw; or decline when another check changed the
     generator meanwhile (a global draw counter cannot be added without the patch either).
   - **Lead decision.**
2. **Library-search indexes are process-wide** [R]. (The coordinator reports this is already fixed by
   commit 17cf846 on branch `import`, with a lock per header index; that commit is not on
   origin/master yet. Kept here as found.)
   - These are `IO.Ref`s that the first `exact?`/`apply?`/`rw?` fills from the current environment
     and then reuses: `Lean.Meta.LibrarySearch.ext`, `starLemmasExt`, `Rewrites.ext`, and the
     symbol-frequency and sine-qua-non refs. See LibrarySearch.lean:161, LazyDiscrTree.lean:1060-1074.
   - Image.lean has `installIndexes`/`setLibraryIndexes` for exactly this, but no code calls them:
     grep over `lean/` finds no caller.
   - So a check can search a tree built from another header's imports: it can miss lemmas that stock
     finds, or offer constants that are not imported. Output then differs from stock.
   - Concurrent checks of different headers also overwrite each other's trees (`ref.set`, with a
     `mark_mt` walk of the tree).
   - **Lead decision.** Key the trees by header identity, which needs a patch or a wrapper around
     these tactics; or decline these tactics while a check of another header runs.

## How each HOT item shows in the /proc per-thread sampler

The sampler reads per-thread `state`, `utime`/`stime` (stat), `voluntary_ctxt_switches` and
`nonvoluntary_ctxt_switches` (status), `wchan` and `syscall`. What each item predicts [I]:

| # | State at sample instants | Context switches | System time | Discriminating sample |
|---|---|---|---|---|
| 1 task manager | Mostly **S**: check threads in `waitAny`/`Task.get`, pool workers waiting for work or the mutex | **Voluntary switches per thread rise steeply with concurrency**: every task end wakes all waiters, most sleep again at once | Moderate (futex wake and wait) | `syscall` = 202 (futex) on many threads at once with one of two addresses, the task manager's `m_mutex` or `m_task_finished_cv`; `wchan` = `futex_wait_queue` |
| 2 `states` take | **R** while spinning; on an overloaded box the spinners get preempted, so also **S** with high **non**-voluntary switches | Non-voluntary rises | Low | Replaying checks' threads show R with utime rising and no progress; `syscall` shows "running" (no syscall) |
| 3 counted shared data | **R** | Unchanged | Low | utime per check grows with concurrency (cache-line transfers), with no change in waits. Tested by `LEANFAST_FREEABLE=0`: the coordinator reports no change, which points away from the header environment |
| 4 global ref gets | R (short spins) | Unchanged | Low | Hard to see; part of the utime inflation |
| 5 sweeps | Sweep tasks on pool workers: R in `mi_collect`, then S in `IO.sleep 1` | Voluntary rises (sleep 1 ms loops) | **High**: `madvise`, and IPIs counted on the receiving cores | `/proc/interrupts` TLB row; `syscall` 28 (madvise) on pool threads |
| 6 polling | S in `nanosleep` | Voluntary at about 200/s per polling thread | Low-moderate | `syscall` = 35 (nanosleep) on check threads |
| 7 lseek | S if contended | Voluntary | Some | `wchan` = `__mutex_lock` or `mutex_lock_killable`, `syscall` = 8 (lseek) |
| 8 /proc reads | R in the kernel | — | **System time** | `syscall` = 0/257 (read/openat) on check threads |

The coordinator's box data during the stall: 44 to 51 threads, mostly S; 8 to 14 cores busy; 1 to 2
cores of system time; nothing in D; 64 workers made it 4 times worse; uncounted headers changed
nothing; the stall lasts about the sum of the checks' solo elaboration times. That fits #1 (an S-heavy
herd, worse with more workers waiting on the same condition variable), with first commands serialized
behind other checks' tasks in one FIFO queue (cause 1). It argues against #3 as the main cause. The
next sample to take is `syscall` and `wchan` at 100 Hz during the stall: futex addresses shared by
most threads confirm #1.

## Patching the runtime: what it takes

[R] Linking today: `embed/build.rs` links `dylib=leanshared` (Linux and macOS) plus an rpath;
`host/build.rs` adds the rpath only. Every Lean function, runtime included, comes from
`libleanshared.so` (DT_SYMBOLIC).

[R] The Linux 4.33.1 toolchain also ships `libleanrt.a` and `libleancpp.a`, plus `libInit.a`,
`libStd.a` and `libLean.a` (315 MB). `leanc --print-ldflags` prints the static recipe that `bin/lean`
itself uses:

```
--start-group -lleancpp -lLean --end-group -lStd --start-group -lInit -lleanrt --end-group
-Bstatic -lc++ -lc++abi -Bdynamic -lLake -lgmp -luv -lssl -lcrypto -lpthread -ldl -lrt -lm
```

`libleanrt.a` has one member per runtime source file:
- `object.cpp.o`: task manager, `mark_mt`, cold paths of the reference counts;
- `io.cpp.o`: `lean_st_ref_*`;
- `thread.cpp.o`;
- `static.c.o`: mimalloc.

`lean_st_ref_get` and `lean_task_*` are external calls from compiled Lean code, so a copy of the
archive with these members replaced patches all of Lean. Inline code in `lean.h` (`lean_inc`,
`lean_dec`, the allocation fast path) cannot be patched without recompiling Lean. macOS is expected
to ship the same archives [I, not on disk].

To build the replacement objects:
- Sources, on disk: `src/runtime` and `src/util` at 819816b (the pinned commit), plus the
  toolchain's `include/lean`.
- To fetch:
  - the libc++ headers of the toolchain's clang 22.1.4 (llvm 35990504). The libc++ ABI must match
    `thread.cpp.o` and the static libc++, so the system's g++ and libstdc++ will not do. Release CI
    takes them from the lean-llvm tarball (`script/prepare-llvm-*.sh`);
  - `uv.h` at Lean's pinned libuv version.
- Flags: `-std=c++20 -O3 -DNDEBUG -DLEAN_MULTI_THREAD -DLEAN_EXPORTING -ffp-contract=off
  -fstack-clash-protection -fPIC -fvisibility=hidden`. Confirm them against the shipped objects.
- The alternative is a full cmake build of the pinned tree with the release preset: about 1 h on 16
  cores.

Patch (i), a `get` that never writes:
- A tag bit in the ref slot means "the value is persistent". It is set by `set`/`swap`, which own the
  value when they store it and can test rc 0. `get` does an acquire load; if the bit is set (or the
  value is a scalar) it returns with no write. Persistent values are never freed, so this is sound.
- Testing rc 0 on the loaded object instead is not sound: it may read an MT object that was just
  freed.
- For MT values, use epoch-based reclamation:
  - readers publish the epoch in their own thread slot, load and inc;
  - writers retire the old value and dec it once every active slot has passed;
  - `take` incs and sets a "taken" bit that only other takers spin on, so readers never wait and
    `modify` keeps writers exclusive;
  - a thread parked by `KillMode::Park` must clear its slot in the signal handler;
  - every runtime reader of `m_value` must be patched too: `mark_mt`, `mark_persistent`, del,
    `ptr_eq`.
- About 150 lines.

Patch (ii), a task manager without the global mutex:
- per-worker Chase-Lev deques plus lock-free per-priority injection queues;
- per-worker futex parking with an idle bitmap, so an enqueue wakes one worker;
- round-robin across per-check queues, with tasks tagged by the spawning check (cause 1);
- dependents as a per-task Treiber stack closed by a sentinel at resolve;
- `mark_mt` before the release store of `m_value`;
- per-task waits for `Task.get` and waiter nodes for `waitAny`;
- freeing a finished task without any lock, and atomic `hasFinished`.
- About 800 lines replacing `object.cpp` lines 700-1360. The riskiest change: a lost wake-up is a
  hang.

## What can be done without patching the runtime (ranked by expected gain, [I])

1. `Engine.states`: shards or a per-slot table, and trimming off the check thread (Engine.lean 911,
   1617, 1728, 1762-1785, 1810). About 20 or 80 lines.
2. One engine task per command instead of about 6; no `hasFinished`/`sleep` polling (Engine.lean
   1349-1407, 1548-1558, 1726-1731, 804-817). About 60-80 lines.
3. `Elab.async false` for every check (`Engine.new`, the `setIfNotSet` for `Elab.async`). Proofs run on
   the check thread: far fewer tasks and task ends. Output equality with stock (message order,
   linters) and the parallel `decide` path, which depends on async, must be rechecked with difftest.
   The coordinator is testing this on the box.
4. Sweep only when idle; no forced collect at check end (Engine.lean 1981-1984, embed engine.rs:906,
   plus a trigger in the memory thread). About 10-20 lines.
5. Builtin ref values made persistent at start-up (Engine.new). About 15 lines.
6. A pipe and an atomic for `leaked` (lf_shim.c, embed runtime.rs; about 40 lines); the footprint as
   an atomic published by the memory thread (Engine.lean 847, footprint.rs; about 30 lines).

Two other agents edit Engine.lean, so this task changed nothing there.

## Runtime patches shipped (embed/runtime)

[R/M] `embed/runtime/build-leanrt.sh` rebuilds the runtime units that the patches in
`embed/runtime/series` touch, with the toolchain's own clang 22.1.4 and the release flags of
libleanrt.a, and swaps those members into a copy of the toolchain's archive (for
`LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=...`). Measured: unpatched, the rebuilt object.cpp.o and io.cpp.o
are identical to the shipped members in .text, .rodata, .data, .bss and undefined symbols. The series:
1. `lean-819816b-task-check-tag.patch` (branch memsig): the per-thread and per-task check tag.
2. `lean-819816b-p0a-task-free.patch`:
   - **P0a.** `deactivate_task` frees a task whose `m_imp` is null (acquire) without the lock. Stock
     order is kept in `resolve_core`, whose `m_imp` exchange (made `acq_rel`) is the resolver's last
     access to `*t`.
   - `get_task_state`'s fast path loads with acquire.
   - The S5 pin of the nested task in `run_task`'s bind path.
   - memsig's `lean_task_check_of` reads `imp` under the lock.
   - Two switches, read once at start: `LEANFAST_TASK_FREE_LOCKED=1` (stock locking, for A/B) and
     `LEANFAST_TASK_STATS=1` (counters of frees by kind, and of notifies and wake-ups).
3. `lean-819816b-p0b-promise-drop.patch`: an unresolved promise whose task holds only the promise's
   token (MT count -1) is freed without resolving it. That avoids the lock and the `notify_all`.
4. `lean-819816b-mark-persistent-local.patch`: `lean_mark_persistent_local` (review A2, see the
   hazard section) and its `Runtime.markPersistent`-shaped wrapper `lean_runtime_mark_persistent_local`.
   New symbols only; nothing calls them yet. Test: `embed/runtime/test/run.sh ARCHIVE`.

None of them adds or removes an allocation, so `maxHeartbeats` (which counts small allocations)
counts as in stock. `embed/runtime/stress/run.sh` is the stress test (16 threads, stock against
patched against patched-locked, checksums must agree). The archive the box uses is on branch
`audit-bin`, with its sha256 and the build command.

**TSan plan.** The toolchain has no TSan runtime, and neither does the lean-llvm tarball (checked:
no `libclang_rt.tsan*`). So:
- fetch the official LLVM 22.1.4 release (`LLVM-22.1.4-Linux-X64.tar.xz`, 1.94 GB, sha256 pinned on
  first fetch) for `libclang_rt.tsan.a`;
- compile all of `src/runtime/*.cpp` with `-fsanitize=thread -DLEAN_TSAN` (lean.h then uses seq_cst
  atomics for `m_rc`), the same libc++ headers, and the patch series;
- link the stress harness's C (also instrumented) against that runtime, the uninstrumented libInit.a,
  and the TSan runtime;
- run `stress/run.sh`'s scenarios at 8 threads.

Accesses inside the uninstrumented Init code are invisible to TSan. That is acceptable, because the
task fields are touched only in object.cpp and in lean.h inlines, and the harness compiles those.
The arm64 run of the same harness (on the Mac) is the only real test of P0a's `acq_rel` change: x86
`xchg` is a full barrier.

## Hazard: `lean_mark_persistent` at run time (review A2)

[R] `lean_mark_persistent` (object.cpp 583-652) plain-stores rc 0 on every counted object it reaches,
**multi-threaded ones included**. Suppose a reachable MT object is also held by another thread, and
that thread's `lean_dec_ref_cold` loads rc -2, then the store lands, then its `fetch_add(1)` runs.
The object then reads rc 1: single-threaded and exclusive. It is updated in place under other
checks, or freed while still in use. Stock calls it only during import, before any elaboration
thread exists. leanfast calls it while checks run:
- Image.lean:923 (`padPersistentRef`);
- Image.lean:1241, 1311, 2019 and 2150 (`freeable = false`);
- Image.lean:2299: the index set, now only over a persistent environment, as of master d51110a;
- Native.lean:204: a fresh handle; fine;
- embed/shim/lf_shim.c:120: the engine, at creation. That is sound only by timing: the engine
  reaches a string shared with `searchPathRef`, which other threads could hold.

The `freeable=0` measurements were taken with this race possible.

Fix: a runtime variant, `lean_mark_persistent_local`, that converts only ST objects and stops at
MT ones, leaving them counted. That is sound: an immortal parent keeps its MT children alive, and
they stay atomically counted; an MT or persistent object only points to MT or persistent objects, so
nothing ST is left under a converted object. Every run-time call above should use it.

[M] Done as series patch 4. `size_t lean_mark_persistent_local(o)` returns how many MT objects it
stopped at; `lean_runtime_mark_persistent_local(a)` returns `a`, for
`@[extern "lean_runtime_mark_persistent_local"] unsafe def markPersistentLocal (a : α) : BaseIO α`.
An ST task is a pure one (`m_imp` null): its value is visited directly, never through
`lean_task_get`. `embed/runtime/test/mark_local.c` checks, against the archive's object.cpp.o:
- every ST kind (ctor, string, array, closure, thunk, ref, pure task, promise, scalar array) ends at
  rc 0;
- an MT child and the promise's MT task keep their exact counts, and an MT root is left alone;
- stock `lean_mark_persistent` on the same shape sets the MT child's -2 to 0;
- 4 dedicated tasks inc/dec one MT object 2 million times each while 20000 ST parents of it are
  marked; its count ends at exactly -20001.

A second stock hazard, found by the test: stock marking of an **unresolved promise** never returns.
It marks the promise's task (rc 0, racing the task manager) and then calls `lean_task_get` on it,
which waits for the value. The local variant stops at that MT task.

Switching the call sites (Image.lean, lf_shim.c) is left to the owners of those files. The dynamic
build cannot use the new symbol, because stock libleanshared lacks it.

## Series patch 5: parking a given-up check on the allocator's slow path

[R/M] Patches: `lean-819816b-alloc-slow-park.patch` and `mimalloc-2.2.3-alloc-slow-park.patch`.

**Where it runs.** Lean v4.33.1 allocates through mimalloc v2.2.3. `lean_alloc_small_object` calls
`mi_malloc_small`, and its fast path pops the page free list (15 instructions, unchanged). When the
list is empty, mimalloc calls `_mi_malloc_generic`. That happens once per free-list extension
(4 KiB, so about every 128 objects of 32 bytes; measured: 1 call per 128 allocations) and before
every fresh page, segment or mapping. Lean 4.33 has no small allocator of its own
(LEAN_SMALL_ALLOCATOR is off). At the entry of `_mi_malloc_generic`, nothing of mimalloc's is held
yet. The patch calls `lean_alloc_slow_path()` there:
- with no host hook (`lf_alloc_slow_hook` is weak), that is one test;
- on an untagged thread (check tag 0), it is one more TLS load;
- otherwise it calls the hook `int lf_alloc_slow_hook(uint64_t check_tag)`. A nonzero return parks
  the thread for good, in a futex wait on a private word.

Cost: bench of 10M alloc+free of 32-byte objects (best of 7), 8.0-8.3 ns everywhere: P0b, patch 5
without a hook, and patch 5 with a hook that returns 0. That is within noise.

**Locks a thread can hold at that point, and what parking would block.**
- mimalloc's own state: none. The heap is per thread, and the hook runs before any page queue or
  segment work. Other threads freeing this thread's blocks use the atomic thread-free lists, as for
  any idle thread.
- The task manager's `m_mutex` (C++ manager). Allocations under it are rare, but parking there
  would stop every task in the process. Checked by owner (glibc records it in
  `__data.__owner`): such a park is deferred.
- `BaseMutex`, `BaseRecMutex` and `BaseSharedMutex` (`IO.Mutex`, `Std.Mutex`, shared/read
  locks). Others would block for ever. They count in a per-thread defer counter (lock and
  successful try-lock enter; unlock leaves). A condvar wait keeps the count, because the thread does
  not allocate while it waits.
- The event loop's lock (uv/event_loop.cpp `event_loop_lock`/`unlock`). Parking there would hang
  every timer and socket. Counted.
- An MT `ST.Ref` taken by `modify`/`modifyGet` (`lean_st_ref_take` leaves nullptr in it). Every
  `get` on that ref would spin for ever, at 100 % CPU and without yielding. Counted: take enters,
  and the `set` that finds nullptr leaves. This is in io.cpp, next to the import agent's
  `lean_st_ref_*` work. It is a 2-line change and has to be kept on their branch.
- Not covered: leanfast's own C locks in embed/shim (none are held across Lean allocation today),
  and host Rust locks (the host decides in its hook).

While the defer count is nonzero the park is skipped (`lean_alloc_park_deferrals`). It happens at
the next slow-path call outside the region, about 4 KiB later. A thread that never leaves such a
region keeps growing, and the memory limits still apply to it.

**For the host.** It must not mark a check given up while that check's threads run shared work
that others wait on. The one such case in leanfast is the header pass: a shared import, and the
`e.loading` promise that other checks wait on. Parking there would leave those checks waiting until
their own cancel. HEADER_PASSES already makes those threads unkillable; the bitmap should follow
the same rule.

That rule did not cover the check after the header pass. It loads the header again, with its
claim in `e.loading`, inside its killable window when the header was let go in between
(`release_memory`) or was not kept: a header with messages, or a static module that imports a
mutable one (`fronts` is not set then). A forced stop, or a give-up followed by a park in the
allocator, left the claim for good. Every later check of that header then waited until it was
cancelled. `tests/test_header_claim.py` shows this before the fix: the claimer was given up. The
next check found the header, but the claim stayed (`header_loads` 1 in the engine's status), and in
the following round a check of that header got no answer in 33 s. Now `Engine.check` takes the claim and loads the header in a dedicated
task, not on the check's thread. It creates that task with check tag 0 (`tmSwitch 0`, as the host's
header pass does), so the task is never parked with a given-up check. The check only waits for that
task, or for its own cancellation (then it declines, as a waiter always did). The task erases the
claim and resolves it whatever happens to the check. Nothing new is locked: the claim is the same
`modifyGet` on `e.loading`, made by the task.

**Pool workers.** A parked standard worker is treated as one blocked in `Task.get` (`wait_for`):
`m_max_std_workers++`, and an idle worker is woken or a new one started. The pool keeps its size,
so no worker is lost, but each parked worker is one more thread until the restart: its stack plus
what it allocated. Dedicated task threads and check threads are not replaced; nothing waits on
them except their own check. `lean_finalize_task_manager` would join a parked worker for ever.
leanfastd exits with `_exit`, so that never runs.

Test `embed/runtime/test/alloc_park.c` (13 checks):
- a thread stops within 23 objects of its bit being set, and others keep growing;
- a taken ref and a held BaseMutex defer the park until they are released;
- the only pool worker parks, and later pool tasks still run;
- tag 0 never calls the hook.

The verdict against P0b is ACCEPT, including heartbeat and maxHeartbeats boundary equality.

**For the Rust task manager (leanrt_rs.o).** It must pick up `lean-819816b-alloc-slow-park.patch`
and `mimalloc-2.2.3-alloc-slow-park.patch`. Then:
- `lean_task_check_get` must give the thread's tag, because `lean_alloc_slow_path` calls it;
- it must provide its own `lean_task_manager_lock_held()` (whether the calling thread holds its
  lock) and `lean_task_worker_parked()` (called with no lock held on a thread about to park for
  good; a pool worker must be replaced, as when a worker blocks in `Task.get`); both are object.cpp
  symbols it replaces, like the other task-manager calls;
- every other region where it holds a lock and may allocate a Lean object must be bracketed with
  `lean_alloc_park_defer_enter`/`_leave`.

## Series patch 6: the careful stop honors the same bracket

[R/M] Patch: `lean-819816b-stop-window.patch` (io.cpp, mutex.cpp, object.cpp, uv/event_loop.cpp),
host side in embed/shim/lf_shim.c (`lf_shim_stop_unsafe`) and embed/src/engine.rs (`on_kill_signal`).

**The careful stop as it was (14de85a).** `Engine::stop` (second rung of the kill ladder, mode Park
or Escape, `careful` true by default) loops for at most STOP_BUDGET (500 ms):
1. `verdict = NONE`; `pthread_kill(thread, SIGUSR2)`.
2. On the check thread, `on_kill_signal`: no KILLABLE slot, return. If `careful` and the interrupted
   pc is not in the main executable's or libleanshared's text (`in_lean_code`, so: inside libc,
   the loader or the vDSO), `refused += 1` and return. Otherwise `state = STOPPED` and spin
   (20 us nanosleep) on `verdict`.
3. The stopper waits up to 50 ms for `state != RUNNING` or `refused` to change. Refused or finished:
   sleep STOP_RETRY (1 ms), go to 1.
4. STOPPED: the prober thread ("lean-probe") runs `lf_shim_probe` (a promise new + resolve, so the
   task manager's mutex and condvar; then `lf_engine_probe` = `Engine.probeShared`, which reads the
   engine's and `Image`'s named shared refs) and `probe_loader` (`dl_iterate_phdr`), within
   PROBE_BUDGET (25 ms).
5. Probe back: `verdict = STAY`; the thread parks for good (KILLED) or escapes. Not back: `verdict =
   RESUME`, the thread returns from the handler and runs on, 1 ms, go to 1.
6. Budget spent: the check is given up, the reaper keeps trying in Park mode (REAP_PROBE_BUDGET 500 ms).

The gap: the probe only covers what it names. A thread stopped while it has any other MT ref taken
out (`modify` leaves nullptr in it) leaves that ref empty for good; every later `get` spins.

**Variant chosen: "busy, retry" (refusal), decided in the handler.** The stop is refused at any pc
where the runtime says it would leave something held, through the existing `refused` path: the
stopper retries 1 ms later, as for a stop inside libc. A pending stop taken at `defer_leave` was
not chosen. It would need a per-thread pending flag and a check in `defer_leave` (fast-path work on
every unlock and `set`), and a second way into the park/escape code from outside a signal handler.
The refusal needs nothing new on either side, and the retry, abandon and reaper rules apply as they
are.

`int lean_stop_unsafe_here(uintptr_t pc)` (object.cpp, exported): 1 when this thread's defer count
(patch 5) is nonzero, 2 when `pc` lies in section `lean_ref_window`, 3 when the thread holds the task
manager's mutex (glibc `__data.__owner`), else 0. It reads one TLS word and two link-time addresses
and makes at most one `gettid` syscall, with no allocation and no locks, so it is async-signal-safe.
The host calls it through `lf_shim_stop_unsafe(pc)`. The shim declares it weak, so it gives 0 with the
stock dynamic runtime, and the probe is then the only line, as before.

Covered, at every instruction:
- MT refs: io.cpp's `lean_st_ref_get/take/set/swap` are in their own section `lean_ref_window`
  (noinline), which covers `get`'s exchange/inc/exchange window with no counter on the fast path.
  `take` now counts before its exchange, not after, so no instruction (in `take` or in the out-of-line
  `defer_enter`) runs with the value taken and the count at 0. The count lasts until the `set` that
  finds nullptr. While its value is out, `set` calls `lean_mark_mt` from outside the section, with
  the count at 1.
- BaseMutex, BaseRecMutex, BaseSharedMutex (write and read) and the event loop's lock: patch 5
  counted from after the lock was taken until before it was released. A stop in between (libc++'s or
  libuv's wrapper, statically linked, so "Lean code") would leave the lock held with the count at 0.
  Patch 6 counts from before the lock call until after the unlock call; a failed try-lock leaves at
  once.
- The task manager's mutex: by owner. glibc sets and clears `__owner` inside libc, which is refused
  anyway.

Not covered by patch 6, so the probe stays as the second line for them: the loader lock
(`dl_iterate_phdr` callbacks run statically linked unwinder code with it held; `probe_loader`), and
leanfast's own shim or host locks.

Fast path: get/set/swap are instruction-identical to patch 5 (same code, other addresses); `take`
has one more instruction on one of its paths; the mutex and event-loop changes only reorder calls.
callgrind, 200k ops each of get, modify and swap on an MT ref and on an ST ref: 41,625,300 Ir with
patch 5, 41,826,155 with patch 6 (+0.48 %, of which take is +200,000 Ir). Wall clock on this box
(load 16-27 on 4 cores, best of 15 rounds per run, 4-6 runs each) is within noise for MT get, modify
and swap (best 13.98/17.60/9.03 ns with patch 5, 14.14/17.25/8.84 ns with patch 6). For ST get the
best was 1.05-1.30 ns with patch 5 and 1.42-1.55 ns with patch 6, and 1.32 ns for patch 6 built
without the section. This may be a code-placement effect of about 0.3 ns, or noise; it needs a
quiet box to settle.

Test `embed/runtime/test/stop_window.c`, with a handler that refuses as the host does:
- 1,000 random stops (SIGUSR2 after 0-2 ms, a refused stop retried at once) of a thread that hammers
  `modify`/get/swap on one MT ref; each time, a second thread reads the ref within 1 s;
- the same for a thread that does lock, allocate, unlock on a BaseMutex.

`STOP_WINDOW_OFF=1` (every stop taken) fails at the first stop. Against the archive with patch 5's
mutex order (counted after the lock, until before the unlock), part 2 fails at stop 2 or 3 in
3 of 3 runs.

Host test: tests/test_index_wait_kill.py with `LEANFAST_TEST_NO_REF_PROBE=1` (lf_shim_probe skips
`lf_engine_probe`, so it keeps only the promise and the loader probe). With a static host
linked against the patch-6 archive it passed 10 of 10 runs, and 1 of 1 with the probe on. Against
the patch-5 archive (same host source; the weak symbol is absent, so the probe is the only line) it
failed 5 of 7 runs.

**For the Rust task manager (leanrt_rs.o).**
- `lean_task_manager_lock_held()` is now called from a signal handler. It must be
  async-signal-safe: an atomic owner word compared with `gettid`, with no lock, no allocation, no
  TLS initialisation and no panic path.
- Every lock it holds that other threads may wait on (queue mutex, per-task or per-promise locks)
  that it does not report through `lean_task_manager_lock_held` must be bracketed with
  `lean_alloc_park_defer_enter()` before the acquire and `lean_alloc_park_defer_leave()` after the
  release. Patch 5's rule said "around", and the order now matters.
- If it ships its own `IO.Ref`, its get/take/set/swap must be placed in section `lean_ref_window`
  (`#[link_section = "lean_ref_window"]`, `#[inline(never)]`) or count with the defer pair from
  before the exchange that empties the ref until after the one that refills it. A `get` that takes
  the value out to increment it must do the same.
- `lean_stop_unsafe_here` itself stays in object.cpp and is not replaced. It finds
  `__start_lean_ref_window`/`__stop_lean_ref_window` at link time (weak), so Rust functions in that
  section are covered without more work.

## The careful stop outside Lean's runtime (static build)

[R/M] Before this change, the handler accepted any pc in the executable or in libleanshared. In the
static build that includes Rust, the shim, libc++, libc++abi, libunwind, libuv and OpenSSL.

**What a check thread runs in its killable window outside Lean's runtime, and what it locks:**
- Host and shim entry points: `lf_tm_current`/`lf_tm_switch` and the runtime's observer
  (`threadmem::switch`), `lf_alloc_slow_hook`, `lf_host_footprint`, `lf_host_stdout_leaked`,
  `lf_dc_*` with the `lean_elab_add_decl` wrapper (lean/declhook.c), `abort` with `lf_embed_fatal`,
  and `exit`/`_Exit` with `lf_exit_error`. None of them takes a lock or uses the Rust allocator:
  they are atomics, a seqlock whose readers skip an odd count, CAS tables, and system calls.
  - The DeclCache pending lease is not a lock: waiters sleep with a time bound, and a stale lease is
    taken over.
  - malloc in declhook is glibc's, and its arena lock is held only inside libc, which was refused already.
- The SIGPROF and SIGSEGV handlers block every signal while they run.
- Lean's C++ code, through libc++. Who waits on these:
  - the IR interpreter's native-symbol cache, a `std::shared_mutex` taken by every interpreter
    that looks up a symbol: other checks;
  - `std::mutex` in `single_timer`, `time_task` and the external-class registry: other checks;
  - the task manager's `std::mutex`: every task;
  - static-init guards.
- libunwind's FDE cache rwlock and the loader lock, held while a C++ exception unwinds: every
  other throw, `dlopen` and `dl_iterate_phdr`.
- mimalloc's abandoned-segment locks: thread exit and reclaim.
- libuv's loop mutex: timers and sockets.
- OpenSSL's locks.

**Fix (embed/build.rs, embed/shim/lf_locks.c, `lf_shim_stop_unsafe`), static build only.** It has two
parts, and both cover code and locks added later by default:
1. A generated linker script (`INSERT BEFORE .text`) gathers into section `lean_text` the text of:
   Lean's archives, the runtime archive's stock-named members, GMP, and the engine's Lean modules
   with declhook.o. A stop with the pc outside it is refused (reason 4).
2. `--wrap` of the pthread mutex and rwlock calls, libc++'s `__shared_mutex_base` and
   `shared_timed_mutex`, and `__cxa_guard_*`. These count held locks per thread, and a stop while
   the count is nonzero is refused (reason 5). This covers locks held while Lean code runs: the
   interpreter cache, Lean's `std::mutex` sites, the task manager, `IO.Mutex`, and static-init guards.
   The wrappers are themselves outside `lean_text`, so no instruction runs with a lock held and the
   count at 0.

Rust locks are futexes and are not wrapped. They are covered as long as the lock is held only in Rust
code. A host lock held while Rust calls into Lean code would not be covered; no such path exists today.

The dynamic build has neither part: libleanshared links libc++ and libunwind internally, so the probe
is still its only line for these locks.

**Tests.** tests/test_stop_window_host.py (static lfembed, `LEANFAST_TEST_STOP_HOLD`):
- 1,000 holds of a check thread that hammers: kernel errors (C++ exceptions and the declhook path),
  `evalConst` (the interpreter cache), task spawn and wait, `IO.Mutex`, and per command the engine's
  host calls. On every hold, `stat` answered in at most 4 ms and a second check in at most 610 ms
  (limit 1 s), with the right answer every time.
- Refusals over 1,025 attempts: 10 in libc, 7 outside `lean_text`.
- Positive control: a thread that holds an `IO.Mutex` about 95 % of the time had 29 of 32 stop
  signals refused as a counted lock.

## Answers to the soundness review (lockfree-review/audit-review.md)

| # | Answer |
|---|---|
| A1 | **Accepted.** The m_value-keyed unlocked free was unsound in stock order. §1 is corrected. P0a keys the free on `m_imp == nullptr` (acquire), with the exchange `acq_rel` (p0-review S3). The upstream reorder was built and stress-tested here, then dropped: it would also need `get_task_state` to test `m_value`, and the two tests must never be mixed. |
| A2 | **Accepted.** See the hazard section above. Fix: `lean_mark_persistent_local`, ST-only; in the series as patch 4 with its test. The call sites are not switched yet. |
| A3 | **Accepted.** `get` must restore with `compare_exchange_strong(nullptr, val)` and `dec(val)` if that fails. io.cpp's `lean_st_ref_*` are now owned by the import agent's check-local-reference patch and the Rust runtime's `IO.Ref`. This fix must be in whichever lands. I will hand it over rather than patch io.cpp in parallel. |
| A4 | **Accepted.** `swap`: load, spin while null, CAS. Same owner as A3. |
| A5 | **Accepted.** Only "finished?" goes lock-free: P0a makes the existing `m_imp` fast path acquire. States 0 and 1, and `cancel`, keep the lock. |
| A6 | **Accepted.** rc 0 is not immortal while images can be unmapped. A tag-bit `get` must not hand out region pointers from process-global refs unless regions are unmapped only at restart, or after a grace period plus a scan. This is a precondition of stage 1, which may be superseded (see A7). |
| A7 | **Accepted.** The tag must be bit 1 or 2 of a pointer, never on scalars, and every raw reader of a ref slot must strip it. The readers: object.cpp 411-412, 640-641, 715-716; compact.cpp 340 and 580; interrupt.cpp 94; lean/shim.c 134. The marker the Rust runtime chose (bit 2 of `m_other` in the object header, `1<<18` in the u32 at offset 4) sits in the value's header, not in the slot pointer. That avoids the untagging problem, and stage 1 should adopt it. |
| A8 | **Accepted.** EBR is deferred. If it is done: a seq_cst fence after the pin; the pin never held across Lean code or waits; Park clears it only after `VERDICT_STAY`; Escape hands over the retire list; per-thread slots with generations and an orphan list at thread exit; the list detached before reclaiming; a byte cap on retired memory. It does not remove the value's RC write. |
| A9 | **Accepted.** Targeted wake-ups use striped `{mutex, condvar}` pairs keyed by task address, or a 32-bit futex word, never notifying through `t`. `waitAny` uses count-held waiter nodes with a re-check after registering. The `wait_for` budget change stays under a lock. A promise drop with waiters still notifies; P0b skips the resolve only when no waiter can exist. The P0a counters (`get_wait`, `get_wake`, `resolve_notify_all`, `worker_wake_*`) measure the herd first. |
| A10 | **Accepted.** No help-while-waiting: it changes heartbeats and `g_current_task_object`. Per-worker deques come only after a profile shows the queue itself, and they keep priority order, dedicated threads and inline sync dependents. |
| A11 | **Accepted, with p0-review S8's correction.** leanfast's `doElabWith` passes `snap? := none`, so the Language.Lean per-command promises are not created. `runLintersAsync`, `elabMutualDef`, `addDecl`, `compileDecls` and `realizeConst` are. P0a and P0b remove their free-side lock rounds. |
| A12 | **Accepted.** Planned for stage 1: a thread-local window depth (take-to-set, thunk evaluation), which `careful` refuses to park inside; a bounded spin, then a futex on the slot; window ages in the watchdog vitals. Until then a parked thread inside a take or a thunk can make others spin for ever. |
| A13 | **Agreed.** `mark_mt(v)` can move before `lock.lock()`. Not done in P0, to keep P0 to the free path. |
| A14 | **Agreed**, subject to A6 and A7. |

## Changes made in this task

- d2500f7 `embed: mark the engine persistent, not multi-threaded`: `lf_shim.c`, one line plus a
  comment. Verified only by compiling the file with `leanc -c`.
- 16abb00: the static link mode (`LF_STATIC_LEAN=1`, `LF_LEANRT_ARCHIVE`).
- 6d7c7d1: the four multi-threaded marks before publishing.
- 112fd1f: the patched runtime pipeline (embed/runtime).
- 4a9330b: P0a.
- P0b: in embed/runtime/series.

## What could not be determined here, and the measurement that settles it

The benchmark machine has no perf. Everything below needs only /proc.

1. **Spinning or atomics versus waiting.** Run the same file set at concurrency 1 and 16, and sum
   `utime+stime` of the process (`/proc/PID/stat`) per file checked.
   - If CPU-seconds per file grow, about as much as wall time, from 1-3 s alone toward 10 s:
     contention burns CPU (#2's spins, #3/#4's atomics, the cache misses).
   - If CPU per file stays flat and wall time grows: threads wait (#1's queue and mutex, the import
     turn).
   - This one number separates the two families.
2. **Where threads sleep.** Sample `/proc/PID/task/*/wchan` and `/proc/PID/task/*/syscall` for all
   threads at 100 Hz during the 16-check wave.
   - `futex_wait*` with the same first argument (the futex address) on many threads: the task
     manager's mutex or condition variable. Look the address up once: the condition variable is the
     one the waiter threads share.
   - `mutex_lock` or `__fdget_pos`: #7.
   - Per thread, the deltas of `voluntary_ctxt_switches` per second (from `status`): #1's herd shows
     as context switches per check thread that grow with concurrency.
3. **#2's hold time and table size.**
   - `status` shows `states`.
   - To get the hold time, time `states.modify` in `Engine.finish` (monoNanos before and after,
     summed into `Stats`), a 5-line instrumentation commit.
   - Spin time in readers cannot be seen without perf. A proxy is a check's replay rate
     (`stats.replayed` / time) at 1 versus 16 checks.
4. **#5's cost.** Delta of the `TLB` row of `/proc/interrupts` (shootdowns) per second during the
   wave, with and without the sweep. The sweep needs an off switch first, such as
   `LEANFAST_SWEEP=0` (about 3 lines).
5. **#3 beyond the header.** Rerun with `LEANFAST_FREEABLE=0`; `scaling` is already doing this. The
   remaining gap that `freeable` does not explain points at the stored states and the header
   `Command.State`.
6. **Not read:**
   - mimalloc's source is not in the container (it is fetched at Lean's build), so the allocator
     points are from memory of the 2.x design [I];
   - the Linux `fdget_pos` behaviour is from kernel knowledge [I];
   - Mathlib's own process-wide caches were not read (no Mathlib here). Grep Mathlib for
     `initialize .* IO.Ref` and `builtin_initialize`, as was done here for Lean core: 73 refs, about
     10 on per-command paths, listed in §4.
