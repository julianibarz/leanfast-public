# Locks and blocking primitives in the Rust side (lf-core, leanfastd, leanfast)

Scope: the server process as built from `rust/`. The Lean runtime, the embedded engine and the Rust
kernel have their own lists; an engine is reached only through `lf_core::Engine`.

## Summary

- The server takes **no mutex, read-write lock, condition variable, channel, `Once` or file lock of its
  own**. `grep -n "Mutex\|RwLock\|Condvar\|mpsc\|OnceLock\|flock" lf-core/src leanfastd/src leanfast/src`
  finds nothing. (The scripted engine in `leanfast/tests/common/mod.rs` has one `Mutex`; it is test code.)
- Shared data is one of: immutable after start (`Config`, `StoreLayout`), an atomic counter or flag, or a
  value handed from one owner thread to another through a lock-free take-all stack
  (`lf_core::sync::Stack`, a Treiber stack whose consumers detach the whole chain with one swap).
- Every mutable structure has exactly one owner thread:
  - scheduler thread: in-flight table, FIFO queue, worker table, timeouts, memory and capacity policing,
    the quarantine table;
  - writer thread: store index, every write to the result cache, the janitor (size budget, age limit and
    disk warning over the result cache and the engine's files), verdict log, audit records, log lines, the
    table of headers for the warm-up and its file, the quarantine's file (its text comes from the scheduler);
  - filing thread (`lf-bugs`, with `bug_dir`): the server's bug bundles and its table of files filed;
  - each check thread: the one check it is running;
  - each request thread: the one connection (or spool request) it serves.
- One table is read and written by several threads at once: the memo of file content hashes behind
  the dependency fingerprint (`lf_core::roots`, used by the host program through
  `leanfastd::by_content`). It is an array of slots of atomics with a sequence number each. A writer
  claims a slot with one compare-and-swap, and when that fails it does not remember the hash; a reader
  that finds a write under way, or a sequence number that moved while it read, counts the slot as
  empty and hashes the file itself. Nobody waits and nothing is freed; a writer that died in the middle
  leaves one slot unused for ever. A fingerprint with enough to do lists directories and hashes files
  with the help of a pool of 7 threads (`lf-deps`, started when first needed). It takes idle helpers
  with one compare-and-swap each on their `busy` flag, never waiting (a call that finds none works
  alone), and pushes its list of work to their inboxes. Helpers and the asking thread take items with
  one atomic index; a helper pushes each result to the list's take-all stack and then marks it done.
  When the asking thread runs out of items it does again itself every item that is taken and not
  done, and takes the finished ones: it never waits for a helper, and a helper's late result is
  dropped with the list. A helper clears its `busy` flag when it runs out of items. Besides the table's counters, the asking thread
  adds what the call cost (files, bytes, time), its helpers' work included, to a thread-local cell, so
  that a request thread can log what one fingerprint read. The writer thread reads the table like any
  reader and writes it to `STORE/deps-hashes.bin` (temporary file and rename, at most every 2 s and
  when it stops); the table is filled from that file before the server starts.
- **No thread that runs a check holds anything of ours that another thread could wait for.** A check
  thread's whole interaction with the rest of the server is: take a job from its own inbox, read one
  cache file, call `Engine::check` (or `Engine::check_isolated` for the rerun after a decline or a panic), push one `Done` event (one compare-and-swap loop). If the thread
  stalls, dies or is given up at any point, no other thread is blocked: at worst one stack node leaks.

## Blocking primitives that remain

| Primitive | Where | Who waits, for how long | Holds anything? |
|---|---|---|---|
| `thread::park` / `park_timeout` (std parker: futex on Linux, dispatch semaphore on macOS) | `Inbox::park`, `Reply::wait` | scheduler: until an event or the next deadline (at most 100 ms); writer: until work arrives or the janitor's next step is due (at most 60 s); idle check thread: until a job arrives; idle fingerprint helper: until it is given a list of work; request thread and warm-up thread: for an answer, in 200 ms slices; engine watchdog (host programs): one period, less when its canary ends | no |
| `accept` | accept thread | until a client connects | no |
| futex wait with a timeout (`lf_dc_wait`, lean/declhook.c; Linux only) | kernel-accept cache (`LEANFAST_DECL_CACHE=1`), on the pool thread of a kernel check, of a `decide` beside the evaluation (`Engine.launchSpec`), or of a `decide` evaluation (`LEANFAST_DECIDE_CACHE=1`) | a check of a declaration another check is already checking: until that one publishes or fails, at most `DeclCache.waitBoundNs` (500 ms), then it checks the declaration itself; the table is claimed and published with compare-and-swap only | no |
| futex wait (`lf_dc_wait`) in a loop, and `IO.wait` on dedicated threads (`DeclCache.splitCheck`, `awaitPiece`) | kernel splitting (`LEANFAST_DECIDE_PAR=1`), on the thread of a declaration's kernel check | a piece (closed `decide` proof) or a whole declaration whose check another thread runs, usually the check started beside `decide` (`Engine.launchPiece`): until it publishes or fails; a claim pending longer than `DeclCache.pieceStaleNs` (600 s) is taken over and checked here | no |
| socket `read` / `write` | request thread | read timeout 10 s, write timeout 30 s, one client each | no |
| `poll` on a child's pipes (50 ms slices), `waitpid` | `proc::run`, on a check thread, stock and pipe engines only | until the child exits or is killed on cancel | no |
| blocking pipe read | pipe engine, on a check thread | until `lfengine` answers; a cancel kills the child, which ends the read | no |
| `sleep` | spool poller (1 ms busy, 10 ms idle), signal watcher in `serve_until_signal` (50 ms), `Server::flush` (200 µs steps, test/host API), scheduler when it stops or leaves for a restart (1 ms steps until the request threads have sent their answers, at most 2 s), client between two tries while no server answers (50 ms, doubling up to 1 s, never past `client_wait_s`) | fixed | no |
| spin with `yield_now` | pipe engine, on a check thread, only while a cancel callback is inside its one `kill` system call | microseconds | no |
| file system calls (`open`, `read`, `write`, `rename`, `readdir`, `stat`, `unlink`, `statvfs`, optional `fsync`) | writer thread (all writes, `warm.json` and `deps-hashes.bin` among them, at most every 2 s; the janitor's walk, at most 512 directory entries per step); request and check threads (one read of one cache entry; with fingerprints by content, a listing of every `LEAN_PATH` root that is not static with one `stat` per file, and a read of each file not seen before: on the request thread before the check, on the check thread after it, some of it on the fingerprint helpers); warm-up thread (one `stat` per entry of a header's search path, and the same fingerprint work as a request thread); scheduler (capacity file, a few hundred bytes, once a second; `/proc/PID/status` or `proc_pid_rusage` per sample; `quarantine.json`, once, before its first event; the restart sign and the restart record, once, when it leaves) | the kernel's own time | kernel-internal only |

The client starts no process and installs no signal handler: it never runs stock Lean.

Bug bundles (`lf_core::bugs`, with `bug_dir`): the client that gives up lists `bug_dir`, writes one
directory under a temporary name and renames it into place; a duplicate gets one small `seen-*` file. In
the server one thread writes them all (`lf-bugs`, `leanfastd::bundles`, started with the server when
`bug_dir` is set), so two of the same bytes never race; it owns the table of files this server filed
and takes its work from an `Inbox`. A request thread that answers without a verdict waits up to 500 ms
(5 ms sleeps) for the scheduler's log line about the check to pass the writer thread, hands the bundle
over and waits for the line that names it on a `Reply` (at most 5 s, then it answers that the bundle is
being filed). The scheduler hands over a bundle for a check it gave up on, and at start one for each
check the server before left behind, without waiting; past 64 waiting such bundles, more are dropped
with one log line. The filing thread holds a give-up's bundle up to 2 s for the request's bundle of the
same file, so that it is a note in it; it waits only for the disk. The server's last log lines are
kept by `platform::write_stderr` in a fixed table of atomics (a sequence number per slot), which a
reader copies without waiting; a slot being written is skipped.

A check that runs again in the server (stopped for memory, or the isolated rerun after a decline or a
panic) keeps its waiters: the scheduler moves them to the new check id and pushes the ended attempt's
outcome onto each waiter's `Slot::interim`, a take-all stack; the request thread drains it in each of
its 200 ms slices and queues one verdict line per attempt. Nobody waits on it.

Who can wait for whom: a request thread waits for the scheduler (bounded slices, and the client drops the
connection and sends its request again after `client_stall_ms` without a heartbeat, which the request
thread only sends while the scheduler's beat is fresh; it gives up with status 75 after `client_wait_s`
without a server that answers). The scheduler waits for nobody during operation; at shutdown it waits up to 30 s for the
writer to drain. The writer waits only for the disk. Check threads wait only for the engine. Nobody ever
waits for a check thread: its result is taken when it arrives, and after `cancel_grace_s` the thread is
written off and replaced.

The scheduler does call into the engine, through hooks whose contract is "must not block": the cancel
callback registered with `CancelToken::on_cancel`, `Engine::kill`, `check_memory`, `external_memory`
and `release_memory` (each under `catch_unwind`). `Engine::dependency_fingerprint` runs on request
threads and the warm-up thread, and once more on the check thread when the check has ended;
`Engine::save_state` runs on the writer thread. An engine that takes a lock inside one of these hooks makes that lock one the scheduler can
wait for, and it belongs on the engine's list. If the scheduler does stall, clients stop receiving
heartbeats, send their requests again after `client_stall_ms`, and give up with status 75 after
`client_wait_s`.

## The store janitor

The janitor (`lf_core::janitor`) is not a thread and has no lock: it is state of the writer thread, which
calls it between queued writes. It walks `STORE/commands` (the engine's files) a step of at most 512
directory entries at a time, pauses three times as long as the step took (as long as the step took while
evicting), and keeps of a walk only the totals and 72 byte counts by age, so its memory does not grow
with the number of files. Measured on Linux with a warm page cache
(`LF_JANITOR_FILES=1000000 cargo test --release -p lf-core -- --ignored --nocapture walk_of_a_large_tree`):
a million files are counted in 2.0 s of work spread over 6 s, and a walk that also deletes a quarter of
them takes 4.0 s of work spread over 13 s.

The engine writes those files itself, on check threads, with no coordination: it writes `NAME.tmp<n>` and
renames. The janitor never deletes a file modified less than `store_min_age_s` (300 s) ago, so it cannot
remove a file that is being written or was just published. A reader that loses a race with a deletion
sees a missing file, which the engine treats as "not stored". The scheduler tells the writer about a
disk warning through the writer's queue.

## The warm-up

With `warm_headers` above 0 the scheduler hands the writer, for every check the engine answered, the
file's header with its directory and `LEAN*` environment; the writer keeps the table and writes
`STORE/warm.json` (temporary file and rename, at most every 2 s and when it stops). No client and no
other thread touches that file; a server reads it once, before its threads start.

A server that finds headers there starts one more thread, `lf-warm`. It is in the position of a
request thread without a connection: for one header at a time it looks which directories of the
header's search path still exist, pushes a `Submit` event and waits for the answer in 200 ms slices.
Before it pushes the event it asks the engine for the header's dependency fingerprint and drops it,
so that the first request with that search path finds the content hashes remembered. It holds
nothing, nobody waits for it, and it is never joined. The scheduler keeps such a check out of the
queue of requests and starts it only when no request waits and admission is open, on a check thread
it starts for this one check beyond `concurrency`; the thread ends after it. So the warm-up never has
a thread a request could use, and at most one check more than `concurrency` runs while a header
loads. Cancellation, the kill ladder, the memory limits, the capacity level, shutdown and restart
treat it like any check.

## The quarantine

The scheduler keeps the table of files that are answered "killed" at once (`leanfastd::quarantine`), by
the hash of their bytes. It hashes a request's bytes on its own thread, but only while the table has
an entry, and the bytes of a check at the moment it is stopped. Every change goes to the writer as
the file's whole new text, which the writer puts in place through a temporary file and a rename.
`leanfastd quarantine` reads or removes the file itself only when no server answers on the socket.

## The engine watchdog

`leanfastd::watchdog` is for an engine that runs inside the server process (the host program in `host/`);
the plain server does not start it. It adds two kinds of thread:

- `lf-watchdog`, one: every `watchdog_period_s` it reads counters (atomics of its own wrapper around the
  engine, and the engine's through `watchdog::Vitals`), asks the engine for a probe that gives up after
  `watchdog_probe_timeout_ms`, and looks whether its canary has answered (one atomic load of a
  `sync::Reply`). It parks between looks, holds nothing, waits for nothing without a timeout, and nobody
  waits for it. The contract of `Vitals` is the one of the scheduler's hooks: no method may wait for a
  lock that a check thread can hold. The wrapper counts the checks inside the engine in a fixed table of 256
  atomic slots (one compare-and-swap to enter, one swap to leave); `Engine::kill` marks a check's slot
  with one compare-and-swap, so a check the server gave up on stops counting as running at once and
  not a second time when its thread comes back.
- `lf-canary`, at most one at a time: calls `Engine::check` with a two-line file and fills the `Reply`.
  It is in the position of a check thread: it waits only for the engine and nobody waits for it. It is
  never joined; if it never returns, the watchdog ends the process.

A stuck engine ends the process with `_exit(75)` after one `write(2)` to stderr: no exit handlers and no
destructors run, because any of them may need what the stuck thread holds. The memory abort and the
normal end of `leanfastd serve` leave the same way, after the writer thread has written everything out.

## The profiler (`LEANFAST_PROF`)

Off by default: then `leanfastd::prof` installs nothing and starts nothing. With `LEANFAST_PROF=HZ[,RECORDS]`:

- a SIGPROF handler, run on whichever thread used 1/HZ s of CPU (one POSIX timer per thread on its own
  CPU clock). It takes no lock and waits for nothing: one atomic add claims a record of the active ring
  (a full ring counts a drop), one compare-and-swap takes one of 64 stack buffers (none free: no stack),
  then `gettid`, `clock_gettime`, `process_vm_readv` on this process, and plain stores. Every signal is
  blocked while it runs, so a SIGUSR2 stop or an asynchronous cancellation of a check thread happens
  before or after it, never inside.
- `lf-prof`, one thread: lists `/proc/self/task` every 50 ms, makes and deletes the timers, reads
  `/proc/self/maps` and the thread names once a second into tables the handler reads with atomic loads.
  Nobody waits for it.
- `leanfastd profile --out DIR`, on the request thread: switches the handlers to the other ring and spins
  with `yield_now` until the handlers that had entered the old one have left (microseconds; it stops
  waiting after 200 ms), writes that ring to DIR and empties it. A second dump at the same time is refused.

## The engine's module-compile export state

Module export (`writeModule`, docs/lake-build.md) uses no lock. `lf_ix_export_begin/end`
(lean/discrhook.c) owns the imported symbol-frequency map and local frequency cache on the calling
thread. The runtime ref wrappers redirect this thread's accesses to the two frequency refs into
that scope; they never take the global refs' values out. Other threads continue using their installed
indexes. A normal return or exception releases the scope in `finally`; a thread stopped by force
can retain its scope, but holds no export lock and cannot block another compile. The stopped thread
must remain parked, as required by the host's existing force-stop protocol.

## Locks inside things we call (not ours, listed for completeness)

| Lock | Taken by | Held for | Can a check thread hold it? |
|---|---|---|---|
| The memory allocator's internal locks | every thread on allocation | nanoseconds, never across our code | yes, like any thread; see "force-kill" below |
| std's process environment lock (read side) | `Command::spawn`, `env::vars_os` in the stock and pipe engines (check threads), in the audit command, once when the watchdog is started | the time to copy the environment; nothing ever takes the write side (the server never calls `set_var`) | yes, shared, never contended |
| std's panic-hook read-write lock (read side) | a panicking thread while the hook runs | one `write(2)`: `leanfastd` installs its own hook that formats one line and writes it without std's stderr lock | yes, shared; the write side is taken once at start |
| std's stdout/stderr locks | `leanfastd` sub-commands (`status`, `audit`, ...) and the single-threaded client only | not used by any server thread: the server logs through `platform::write_stderr`, a bare `write(2)` | no |
| std's thread-spawn bookkeeping | accept thread, spool thread and scheduler when they start a thread | microseconds | no |
| Kernel locks behind system calls | everyone | the kernel's business | n/a |

`blake3` (built with its `pure` feature) and `libc` contain no locks.

## Force-kill (second rung of the ladder) and what it requires of the engine

The server never terminates a thread asynchronously. After a cancelled check has not returned within
`cancel_grace_s`, the scheduler calls `Engine::kill(id)`, counts the thread as lost, starts a
replacement, and carries on; the lost thread ends by itself if `check` ever returns.

Stopping the thread for real is the engine's job, and two facts constrain it:

1. A thread stopped at an arbitrary instruction may be inside the allocator and hold its lock for ever.
   The stop must therefore happen at a point the engine controls (Lean's own cancellation or heartbeat
   checks, or an allocation hook), not through `pthread_cancel` or a signal that unwinds from anywhere.
2. Unwinding a Rust frame with a foreign exception or `pthread_exit` aborts the process (measured here
   on Linux). So the Lean work that may be force-stopped must run on a thread the engine created, with
   only C/Lean frames on its stack; `Engine::check` waits for it without a lock and returns a
   decline (`CheckResponse::fallback` set) when it was stopped.

With that arrangement a killed Lean thread holds nothing of the server's, by construction: server state
is never reachable from it.

## Memory attribution: what is measured now, and how to make it exact

Now: the scheduler samples every `memory_poll_ms` (250 ms) the server's own footprint
(`phys_footprint` on macOS, anonymous + shmem + swap on Linux) plus `Engine::external_memory()` (child
processes of the stock and pipe engines, read per process). At the same poll it asks `Engine::check_memory` once for every
running check, and takes one sample of `ServerOptions::thread_memory` (by default one
`lf_core::threadmem::Sampler::sample()`): the fresh memory the threads that work for each check have
touched since it started. Both figures of a check, at the last poll and at its end (`memEndBytes`,
`threadMemBytes` in the embedded engine's stats, so that a check shorter than the poll has them too),
go into its verdict line (`mem_last_mb`, `mem_peak_mb`, `mem_thread_mb`) and into `status`
(`checks[].mem_bytes`, `checks[].mem_thread_bytes`).

**The per-thread figure takes no lock and starts no thread.** `lf_core::threadmem` is two fixed tables of
atomics (256 thread slots with a sequence number each, 256 checks) and one thread-local "current check".
A thread that starts or resumes work for a check switches its slot with a few atomic stores; the
sampler reads every slot (`getrusage(RUSAGE_THREAD)` for itself, `/proc/self/task/TID/stat` for the
others: minor faults, i.e. pages touched for the first time) and retries a slot whose sequence number
moved. A thread that finds no free slot works uncounted (counted in `uncounted_switches`). Lean's task
pool threads take on the check of the task they run: in the runtime source by a check tag that
`alloc_task` copies from the spawning thread and `run_task` sets around the task
(`embed/shim/lean-819816b-task-check-tag.patch`), and until that patch is in the runtime by an
in-memory patch of the three call sites of `alloc_task` in `libleanshared` (`embed/shim/lf_taskhook.c`,
off with `LF_TASK_HOOK=0`, never on macOS). Where neither is there, `threadmem::pool_covered()` is false
and `thread_memory` gives nothing. Without lr-alloc's live count per check
the host turns transparent huge pages off for the process (`PR_SET_THP_DISABLE`), since a 2 MB fault
counts as one page; with it (every per-check decision then rests on live bytes) they stay on.
`LF_KEEP_HUGE_PAGES=1` keeps them in any case, `LF_KEEP_HUGE_PAGES=0` turns them off in any case.

A limit per check comes first (`memory_check_gb`, 3 on Linux, 0 on macOS): **a running check is over its
limit only when both figures are at or over it**, the engine's (which can count what grew beside the
check) and its own threads'. Such a check is cancelled at once whatever the footprint is, answered
"killed" with exit code 137 and put into the quarantine (events `check_limit`, `memory_killed`,
`server_killed`); it does not run again. Every check over its limit at a poll goes at that poll. The
checks beside it are neither stopped nor charged for it. A check over by the engine's figure only is
logged once and runs on. Without per-thread figures (macOS, or no pool hook) this limit does nothing
and the process limits below decide.

A check cancelled for memory, by this limit or as the victim at the hard limit, is watched at
every memory poll while it stops: if `memory_kill_wait_s` or more after the cancel its figure is
above the one at the cancel and above the one of the poll before, it goes to the second rung at once
(`Engine::kill`, thread given up) instead of after `cancel_grace_s`.

With `memory_drain_s` above 0 (the default) the process limits are steps of one escalation, each logged
with the footprint. No check is stopped on a guess below the hard limit:

- Above `memory_soft_gb`: nothing new starts, and the engine is asked to give memory back
  (`Engine::release_memory`).
- Still above after `memory_release_wait_s`: the server drains. Running checks get `memory_drain_s` to
  end, requests wait, then the server leaves with status 75 for its supervisor; whatever was in flight
  or waiting is answered "retry" and its client asks the next server.
- Above `memory_hard_gb`: the server drains at once, and one running check is cancelled
  (`memory_victim`, by default `largest_or_longest`: the largest per-thread figure when every running
  check has one, else the largest `Engine::check_memory(id)` when every one has that, otherwise the one
  running longest). With `memory_victim_answer` "retry" (the default) it runs again in the server,
  ahead of the queue, once its cancelled attempt has ended and the footprint is under the soft limit
  (or in the next server, after a restart); its client only waits, and nothing is quarantined. Stopped
  for memory a second time, or with "killed", its client gets "killed" with exit code 137 and the file
  goes into the quarantine. After `cancel_grace_s` without an end the check goes down the kill ladder
  like any other; a victim whose thread was given up makes the server drain as well.
- Above the limit with nothing running for `memory_idle_exit_s`, or above `memory_abort_gb`: the
  server leaves the same way at once.
- Above `memory_idle_restart_gb` (a lower limit, off by default) with nothing running for
  `memory_idle_exit_s`: the server leaves as well, and nothing starts in that time. This sheds what
  checks leave behind at a moment when no check is lost.
- Back under the soft limit at any step: checks start again.

With `memory_drain_s` 0 the soft limit only holds admission and the hard limit cancels one check per
`shed_cooldown_ms`.

The stock and pipe engines report exact per-check figures (one process per check). The per-thread
figure is gross, not net: pages a check's threads give back and touch again count again, and memory a
check's objects keep after other threads free them is not taken off. That is why it is one of two
figures and not the only one. Live bytes per check (a heap per check, or a counter per check in the
allocator's paths) would be net; neither is built.
