# STATE of the memlimits round (resume here if the session was cut off)

Done (pushed on branch memlimits):
- 9778dde engine: given-up checks whose threads use no processor (parked) are "inert" and do not count
  toward watchdog_abandoned_threads; stop/give-up logging; ELF symbolizer; tests/test_inert.py.
- 2caa60f server: no quarantine for a timeout or a check that did not stop (Time/Stuck dropped on load,
  every entry tied to its release); timed-out files rerun in the heavy lane; header passes are not
  given up (header_spared); early force only for memory; orphaned pool threads park.
- 53e7c85 merge of master 40669dd.
- Defect 1: the solo lane is one check with its memory reserved (need, at most the solo limit), not an
  empty machine. It starts when footprint + reservation fit under the soft limit; others start beside
  it while they fit beside what it has not taken; a waiting solo check holds back heavy work only after
  30 s (SOLO_WAIT_BOUND), never shared-lane checks. Status memory.lanes.solo_wait_reason/solo_wait_s.

- Defect 3a/3b: a check's memory figure (Flight::thread) is what its threads touched scaled by
  min(1, footprint growth over the idle base / everything touched); stops, lanes, need_bytes and the
  culprit figure use it (touched_bytes and memory.touched_scale in status). Churn test in e2e.rs.
- Defect 3c: one deadline per request: timeout_s counts the run time of all its attempts
  (Flight::ran_before); waiting in the queue or a lane does not count.

- 32117f8 Defect 1, d71ec45 Defect 3, eeba111 merge of master 4bf5ba9 (release5 bundles; give_up_as
  keeps marked.push -> quarantine -> bundles.file_later).
- 2e285b7 bundles.rs reworked: a repeated timeout is a fresh 124 check whose answer names the first
  bundle (a seen-* note); a deaf thread after an asked cancel files "its thread was given up" and is
  checked afresh when asked again. Each memory poll reads touched, then the footprint, then scales
  (the scale used the previous poll's footprint). tests/test_park.py lets the footprint settle 1 s
  after the park before its 4 s window.
- Verified on the static server (LF_STATIC_LEAN=1, leanrt-p6): all Rust tests, clippy, test_inert,
  test_park, test_stall, test_crash, test_overflow host phase.

mimalloc purge delay: fa0ca7b sets it to 1000 ms at engine start (embed/src/threadmem.rs
set_purge_delay, LF_MI_PURGE_DELAY_MS overrides, -1 allowed but not advised: the footprint becomes a
high-water mark). engine.own.mi_purge_delay_ms. It reaches the static mimalloc (one copy in the
binary; madvise DONTNEED on a GMP churn check: 206 calls / 1830 MB at 10 ms, 109 / 927 MB at 1000,
74 / 380 MB at -1). On the runtime thread's purge-churn program (tests/test_purge_delay.py
rtchurn.lean) touched drops from 845 MB to 565 MB; the test asserts at most 80%.

glibc arenas (the soak's touched >> RSS hypothesis): not a churn source, measured with malloc_info
per 200 ms (LD_PRELOAD sampler) and strace -k on madvise/mmap/munmap/mprotect, on rtchurn.lean and
on a check of 8 dedicated threads per round doing 2 KB-400 KB GMP products. glibc never madvises
(no heap_trim/shrink_heap), arenas never shrink; the limb set grows one arena to 122 MB once, by
31.3k mprotect calls of 4 KiB (system calls, not refaults; top_pad applies to new heaps only).
Remaining DONTNEED comes from mi_os_decommit_ex and glibc's thread-stack advise at thread exit.
Routing GMP's limbs to mimalloc (mi_malloc/mi_realloc, mi_free by mi_is_in_heap_region, glibc
blocks moved on realloc) was measured and not kept: rtchurn touched 597 -> 521 MB, mprotect 31k ->
193, but the thread-churn check touched 16 -> 60 MB (fresh mimalloc pages per new thread).
GLIBC_TUNABLES top_pad 64 MiB / trim 1 GiB / mmap 32 MiB: every arena reserves 64 MB, minflt 77 ->
98 MB on the thread-churn check; not advised.

Soak 3 P0 (all pushed on memlimits):
- a2580a2 heavy_fits: footprint + need <= soft (unless nothing else runs).
- d500f9a stops by the floor: min(touched_i, real growth - everything else touched); the proportional
  share stays for need, lanes and victims. Status checks[].floor_bytes.
- f3822a7 a cancelled memory victim that grows is given up at the first poll over the soft limit or
  past 1 GB of real growth since the cancel; memory_kill_wait_s 0.25 s by default; held compares
  touched with touched (it compared a scaled share with touched pages).
- 54fcbfe GMP's allocate/reallocate call lean_alloc_slow_path, then GMP's defaults (glibc); free
  untouched. engine.own.gmp_park_check; LF_GMP_HOOK=0. tests/test_gmp_park.py.
- 70ef64f per-check live bytes from lr-alloc (lr_alloc_live_bytes / lr_alloc_tag_release) when
  linked; memory.per_check_source. tests/test_live_bytes.py needs the kcache2-alloc-p6 archives.
linux/leanfast.linux.json still sets memory_kill_wait_s 1 (release agent's file).


lr-alloc give-back (lf_core::allocstat::GiveBack; lr_alloc.h of runtime 50c89e8, archive
bin/rc-p7-once-nat-kc5-trim on box-trim1 bf19448), looked up with dlsym (none on mimalloc builds;
LF_ALLOC_GIVEBACK=0 ignores it):
- lr_alloc_purge() from the engine's memory thread every 500 ms while no check is watched (the full
  round with Lean code stays every 2 s); engine.own.lr_alloc_purges / _purged_bytes.
- lr_alloc_trim(0) from the scheduler (ServerOptions::give_back, at most once a second): at the first
  poll over the soft/hard limit before admission is held (a footprint back under it holds nothing),
  before each memory restart (abort limit, idle limit, over the limit with nothing running, the end of
  a memory drain: back under the limit, the server stays and checks start again), and when the server
  goes idle; one log line each ("...: the allocator gave back N MB (lr_alloc_trim) in T ms; footprint
  A MB, now B MB; allocator committed ..., resident at most ..., free ..., ..."). Also after
  each engine release (memory thread, engine log).
- lr_alloc_stats() in status memory.allocator.stats, with trims / trimmed_bytes / last_trim, and in
  every memory decision line, each trim line and last_decision.allocator. All of lr_alloc_stats_t:
  the ten counters, and from a runtime that fills them (89cba33 on: lr_alloc_stats returns the whole
  216 bytes; an older one 80, and then these keys are left out) the page walk's live_bytes,
  free_in_use_bytes, remote_wait_bytes, pages_{current,partial,full,abandoned}_bytes,
  abandoned_live_bytes, uncarved_bytes, young_bytes, pinned_bytes, split_pages, glibc_{os,used,free}_bytes,
  ticker_runs and ticker_state ("not started", "asleep", "awake", "off"). The walk costs a few ms per
  GB in use; it runs only at those points.
- lr_alloc_thread_abandon() is looked up but not called: the only host point where a thread parks for
  good is lf_alloc_slow_hook, which the runtime calls at the entry of the allocator's slow path and
  which may defer the park and return into the allocator with the heap it holds. The call belongs in
  the runtime's lean_alloc_slow_path, after the deferral checks, before the futex wait.
- Measured (tests/test_give_back.py, anonymous RSS over its value before the check, 4 s after it):
  rtchurn 227-230 MB with the give-back, 527-528 MB without; a burst of short-string lists on 4
  tasks 111 MB, 220-221 MB (3 runs each). A big-Nat burst gives back less: GMP's limbs are glibc's,
  which neither lr-alloc nor its trim sees (glibc never trims, above). What stays of lr-alloc's is
  in pages neither free nor given back (big-Nat burst: stats resident 225 MB against 101 MB before,
  free 0), also when the burst runs on the check thread alone; not diagnosed here
  (candidates: lr_alloc_thread_collect in the lr-tasks worker loop, pages abandoned at the check
  thread's exit that the purge does not take).

rc7 soak t250 (lf-bench-9, 8e99f77; repro/rc7-soak/excerpts.txt on rc7-soak-logs bbad18e): two 124s
from memory handling.
- Victim floor (memory_victim_min_gb, default 1): a check is stopped for the process's memory (soft,
  hard, abort escalation; not its own per-check limit) only when its own figure (Flight::thread: the
  allocator's live bytes, else its share of the real growth) is at least that and a quarter of the
  footprint; within ABORT_HORIZON_S of the abort limit the minimum alone. The soak stopped checks at
  0.0 GB ("the largest by its own threads", 23:31:42-43) and 0.5 GB of 41 GB ("fastest growth",
  00:16:56). With no check over the floor nothing is stopped: admission stays held, the allocator
  trims, one log line per 10 s ("no running check holds ... no check is stopped"), status
  memory.victims_spared, last_decision.choice "none: no check over the victim floor". Only where
  the host counts memory by thread.
- memory_held_restart_s (default 120): admission held for memory that long while requests wait
  (queued or held for another run), with given-up checks holding more than half the excess over the
  soft limit: the server drains (memory_drain_s, default now 60) and leaves; one log line with the
  figures; status memory.held_memory_drains. The soak: t250_7ce83167727c_ev waited 760 s behind
  given-up memory until the 16 running checks happened to finish, then its requeued run 15 min in
  the next server; the client's 1800 s cap ended it.
- Run time across servers: the client sends LEANFAST_RAN_MS (proto::RAN_ENV) with each request; a
  server answers such a client "retry" as Response::RetryRan with the check's run time here and
  before, and the next server's deadline (timeout_s) counts it (Flight::ran_before).
- Stop refusals outside the free loop (a futex, a syscall): stop() pauses 1 ms doubling to 16 ms
  within its 500 ms budget (some 35 signals, the soak 409). The soak's "refused 450 times in 5 s"
  of a given-up check is the process-wide count: mostly the next check's stop.
- linux/leanfast.linux.json (release agent's file) still sets memory_drain_s 20.

lr-alloc tag reclaim (embed::reclaim; runtime c18833c, lr_alloc_reclaim.h, contract in
runtime/docs/reclaim.md section 6): on when the runtime has lr_alloc_tag_reclaim /
lr_alloc_thread_parked / lr_alloc_reclaim_impure (dlsym) and lr-tasks' lean_task_check_set;
LF_TAG_RECLAIM=0 turns it off. Needs the libleancpp with the H1 and H16 fixes, which names itself
from stage rc-p7-once-nat-kc5-reclaim2 on: lean_lf_reclaim_safe_v1() (its own archive member) must
exist and answer 1, else reclaim stays off with one engine log line ("tag reclaim off: ...") and
status engine.own.tag_reclaim.off saying why (tests/test_tag_reclaim.py LF_RECLAIM_EXPECT_OFF=1: ok
with the rc-p7-once-nat-kc5-reclaim archives, which carry the fixes but not the marker).
- E1 tags only through lean_task_check_set; E2 the stop handler's Park mode calls
  lr_alloc_thread_parked before it pauses (Escape ends the thread); E3/E4 as before (results on the
  check's own thread, cancel token set before the stop); E5 tags are check ids.
- A check whose thread did not end normally (check_mode pushes it to given_up) is put on the memory
  thread's reclaim list; its tag's lr_alloc_tag_release is held (lf_core::allocstat::hold_release /
  end_hold / release: the scheduler's release goes through it) until the reclaim ends. The memory
  thread reclaims after lf_shim_forget_check, every 500 ms while the runtime answers RUNNING, for at
  most 120 s; then the memory stays and the release goes ahead. One engine log line per end
  ("its memory was reclaimed ..." with the stats, or "not reclaimed: ..."); status
  engine.own.tag_reclaim (reclaims, bytes_freed, bytes_madvised, retries, refused, timed_out, impure).
- Measured (tests/test_tag_reclaim.py, archive: leanrt c18833c features of rc-p7-once-nat-kc5-trim +
  tag-reclaim, with the kc5 libleancpp, no H1 fix; 3 runs): a check holding some 500 MB of strings,
  given up over memory_check_gb 0.25: reclaimed in 1 try, 105-117 ms, 302-321 MB in 6.8-7.2 M blocks
  freed, 291-310 MB given back; anonymous RSS over the base 5 s later 22-23 MB with the reclaim,
  310-344 MB without. A check running beside it through the reclaim, and checks after it, get stock's
  answers, the same with and without.
- A given-up check whose own thread the stop cannot reach (the check thread waits in a futex for a
  task): before runtime 0e00d6b the runtime answered RUNNING until the 120 s end. With the reclaim RC
  (bin/rc-p7-once-nat-kc5-reclaim, runtime 92377f8) it is reclaimed: tests/test_tag_reclaim.py's
  task-wait case (timeout 2 s, grace 1 s) 606 MB in 26.5 M blocks freed in 1 try, RSS 766 MB peak back
  to 158 MB; tests/test_park.py 543 MB after 1 try in 0.2 s.
- End-to-end on box-comb5 7ef46b3 with the reclaim RC (static, LF_TAG_RECLAIM=1): test_tag_reclaim
  (hog 3 MB over the base with the reclaim, 386 MB without), test_park, test_give_back,
  test_live_bytes, test_memory_guard, test_headers_memory, test_index_kill, test_native (with
  LEANFAST_NATIVE_LIBS) ok. test_memory fails with lfengine-static on every lr-alloc runtime (memory
  not back within its waits; the earlier trim RC bf19448 the same or worse; stock dynamic lfengine ok):
  lfengine has no host give-back, not a reclaim matter.
- box-comb5's cancel_grace_no_memory_s (default 30 s) lets a timed-out check without memory pressure
  run to its end; test_park and the task-wait case set it to 1 (tests/test_crash.start_with_optional
  drops the key for a server that does not know it).

Stops that end the work (stopfix, on a1d65b5; tests/test_stop_latency.py):
- Finding (perf probe lf-bench-2): a stopped check's work went on in exact?'s import index
  (LazyDiscrTree) for ~20 s / 0.9 GB while status said running 0. Two builds escaped the stop:
  stock's findImportMatches (its own Core.Context: no cancel token, maxHeartbeats 0, every exception
  caught per constant) and the engine's shared prime (by design ignores cancel; it ran as the check's
  work, tagged with its id, so it was charged to it and parked with it).
- Stock's build: the static link wraps l_Lean_Meta_LazyDiscrTree_findMatches(Ext)___redArg
  (lean/discrhook.c, --wrap in lean/build.sh and embed/build.rs) into Image.lean's
  `cancellableBuild`: once the caller's cancel token is set every constant left adds nothing, the
  cache refs are put back as before (no partial tree kept), and an interrupt is thrown.
- The shared prime runs as no check (`asNoCheck`, lf_tm_switch 0) and notes who wants it (askers:
  the check, or the check of the header pass via lf_check_asker, since the header pass works for no
  check); between chunks it stops when every asker was cancelled (engine.rs CANCELLED ring,
  lf_check_cancelled), logs "index build stopped: ...", and its key is dropped so a later check
  builds it again. An asker 0 (warm-up, tests, more than 64) keeps it wanted for good.
- Scheduler: a check the engine let go of while its threads still work stays in `lost` (counted
  against workers) until its threads end or are inert (<20 ms CPU in 1 s); status stopping_checks,
  stopping.{ended_later,went_inert}, lost rows engine_returned/threads.
- Measured, cancel during the build of `import Lean` exact? (4 cores, static reclaim2 stage): before,
  own build: answer at once but 1-5 pool threads ran on until parked at an allocation; shared build:
  went on 1.2-1.9 s, +150-206 MB, charged to the check. After: quiet 0.08-0.13 s (own) and 0.06 s
  (shared) after the cancel, RSS +0 MB, no thread parked, next check stock's answer.
- rc8 T250 soak bundles (repro/t250-bundles-rc8, 11 given-up): none was a thread that ignored its
  cancel. 6 were memory victims stopped by force 0.2 s after the cancel as "still growing" with 0-17 MB
  more by their own threads (pages touched is monotonic; any growth counted over the soft limit), 4
  "ignored" the grace (10 s); in all, the thread that ran on was tearing down after its interrupt
  (~type_checker::state, unordered_map<expr,expr> __deallocate_node, lr_free free_loop, mi_free,
  lean_dec_ref_cold over 8-14 GB built by kernel `decide`), the stop refused there (outside Lean's
  code), then "could not be stopped safely" and an exit 75 over the hard limit. Now: early force needs
  FORCE_MIN_GROWTH (64 MB) real growth (min of own-thread pages and footprint growth since the cancel);
  a given-up check whose threads still work, given up < TEARDOWN_WAIT (90 s) ago, with the footprint
  not growing, holds admission instead of draining over the hard limit (`teardown_wait`, both drain
  sites in escalate/relieve and the held case); the abort limit still applies. The teardown itself
  (freeing GBs of kernel cache nodes one by one) is libleancpp's: a heap per type_checker freed at once
  would make it fast; not done here.
- fA3 (comb6 gate, repro/fA3-hang): warm-up checks returned after their cancel with 1-3 threads still
  working for them (the shared prime, then tagged as the check) and 7 threads parked at allocations;
  a header pass then waited 300 s for the watchdog. Commit 1 makes the prime work as no check. And the
  allocation park (lf_alloc_slow_hook) now puts off a park while the thread holds a counted lock
  (lf_locks_held: pthread mutexes and rwlocks, std::shared_mutex, static-init guards; Std.Mutex is a
  pthread mutex), as the careful stop already did; status memory.parks_deferred_held. A taken shared
  Lean reference (`IO.Ref.modify` over an allocation) is the runtime's own park deferral (lr_refs'
  lean_st_ref_take enters lean_alloc_park_defer, set leaves it). tests/test_park_held.py: Std.Mutex
  held over allocations in a given-up pool task: parks put off (206 in one run), then it parks
  outside the lock; the next check is answered.
  Tried and dropped: counting lean_st_ref_take/set by --wrap. The interpreter reaches them by dlsym
  (the exported C names), around the wrap, and the count stuck at 1: the thread never parked.
- Given-up bundles attach the stack dump of the give-up (`attached/<dir>`, first 8 per server).
- Teardown interim (second stopfix commit; the runtime's reclaim3 brings the stoppable teardown):
  a given-up check is "tearing down" (sched.rs `tearing_down`) while its threads still work (an
  inert one leaves `lost`), it was given up < TEARDOWN_WAIT (90 s) ago, and its own threads have
  grown < FORCE_MIN_GROWTH since the give-up: by the allocator's live count of its tag where there
  is one (`GivenUpHeld::live`), else touched pages (a page trimmed and touched again counts twice
  there, so live is the one to trust). What it holds (live count, else touched; not
  `GivenUpHeld::now`, which an idle poll folds into the idle base) is left out at the soft limit
  (admission, escalate's back-under test, the idle limit) and of the held-memory restart, and its
  worker slot is not occupied (`occupying_lost_workers`, also for `healthy`); the hard and abort
  limits count all of it. Status memory.tearing_down_bytes / tearing_down_checks, one log line per
  check. The give-up path is unchanged (give_up, park at the next slow path, tag reclaim), so a
  runtime whose teardown parks ends the state by itself: the thread goes inert, `lost` drops it.
  tests/test_teardown.py: a pool task holding ~320 MB lets it go over ~16 s with a Std.Mutex held
  (unstoppable, unparkable, busy) after its give-up, the soft limit 150 MB over the base: a plain
  check sent meanwhile is admitted at once (0.0 s, 3 of 3 runs), no drain or exit, the footprint
  falls 360 -> 140 MB as it frees. Without the discount (an instrumented run where it was 0): the
  server left with status 75 a second after the give-up (soft limit, nothing running).
- Not covered: callers of findMatches from interpreted code or a native lib (not through the wrap);
  pool tasks in CPU-only loops that never allocate or check the token; a thread that allocates only
  large objects is never parked (the runtime parks on the small-object slow path only: a runtime item).

abortfix (on retryfix 6122c96): no memory exit while something can still be stopped.
- Abort limit (`police_abort`): every running check that grows by its own threads is stopped at once
  (no floor, no cooldown), the largest when none grows; the engine is asked to let go of memory each
  poll (pending reclaims of given-up checks run). The server leaves only past abort + margin, margin
  = min(4 GB, (MemTotal - abort) / 2), or when nothing is left to stop or reclaim (no uncancelled
  check, none stopping, no given-up check with a reclaim pending). Status memory.abort_margin_bytes.
- Early stops (`police_early_stop`): a check whose own sustained growth would take the footprint over
  the hard limit within the stop path's latency (poll + cancel_grace + measured cancel-to-end of
  memory stops, EWMA, initial 5 s; clamped 2-30 s; status memory.stop_latency_s) is stopped before
  the hard limit; memory.early_stops. Between soft and hard otherwise: no stop unless a running
  check grows and the footprint at its sustained rate would cross the hard limit within that
  latency (without figures by thread: as before). Reassessed every 2 s (REASSESS) outside the abort
  horizon.
- Victim (`victim_by_reach`): the check that takes the footprint to the abort limit first: fastest
  own sustained growth, the largest of those within CLOSE_RATES as tie-break; with nothing growing,
  the largest. No victim floor (memory_victim_min_gb accepted and ignored; victims_spared gone), no
  "running shortest" rule.
- Sustained growth (`Rate::sustained_bytes_s`): of the least held (lower envelope: lowest of the
  window's newer half less lowest of its older half), and 0 until a whole window (1.5 s) of history.
  A churning figure (live 200 -> 800 -> 200 MB) does not grow; a check's start-up jump is no rate.
- Drains past their deadline stop the stoppable growers and wait for them to end; they cut only
  checks that hold still. The idle exit asks the engine to release memory, waits 2 s and any pending
  reclaim, trims, and only then restarts.
- Exits are split: one that cuts running checks ("memory-driven restart") vs an idle one. Log line
  says which; status memory.exits.{cutting,idle}; the restart record (SOCKET.restarts, status
  restarts) has cut.{cutting,idle} and checks_cut in last/recent; verdicts of cut checks carry the
  event exit_cut.
- Huge pages: with lr-alloc's live count per check the host keeps transparent huge pages (every
  per-check decision is live bytes); without it, off as before. LF_KEEP_HUGE_PAGES=1 / =0 force
  either way. Status memory.huge_pages {mode, off}.
- predictfix (rc9h b525ee2): stops on a projection (police_early_stop, the abort horizon, the hard
  limit in sight in relieve) only for checks `may_predict` allows: at least two checks running, not
  alone in the solo lane, never one stopped on a projection before (Flight::predicted, kept across its
  requeue). The projection uses growth sustained over 10 s (Flight::long_rate, least-held) and a stop
  latency of at most 5 s, the median of the last 16 measured cancel-to-end times. The hard and abort
  limits apply as before. rc9g/rc9h: 5b35e alone was stopped on each burst (2.4 GB/s x 15.2 s) and
  never answered.

zeroown (on rc9i 4b14e82): rc9i soaks, lf-bench-9 and lf-bench-3b.
- Attribution is right: c7e519e8e446_review alone holds 0.01 GB own (2.5 GB process) and the soak's
  own 5-6 MB matched; native_decide (interpreter), `decide +kernel` and `#eval` work carry the check's
  tag (measured on this build: own 1.4/5.4/1.2 GB tracks the footprint). The wrong figure was the
  engine's: the process's growth since the check began, charged to every check beside the one that grew
  (c7e519: 27-34 GB, 304046790819: 31 GB). `charge`: a check's figure (mem_bytes, its peak, the
  record's mem_peak_mb, the decisions' engine figure) is the engine's capped by its own (with lr-alloc,
  its live count). Status checks[].process_growth_bytes has the raw figure, memory.unattributed_bytes
  what no running check's own figure and no given-up check accounts for (charged to none).
- No stop on a projection: police_early_stop, the abort horizon (and ABORT_URGENT), the hard limit in
  sight in `relieve`, and the soft-drain "still growing" stop are gone; Flight::long_rate/predicted
  and may_predict with them. Stops happen at the hard limit (growing over it, or holding still there
  per memory_release_wait_s) and the abort limit (`police_abort`, one at a time; the margin exit is
  the safety net). memory.early_stops stays 0.
- Victim (`victim_by_reach`): the largest by its own figure, never a smaller one because it grows;
  only when that figure is >= max(256 MB, footprint/64) and, beside a larger check that may not be
  stopped (the solo lane's), >= a quarter of the footprint. No figure: never chosen. None such:
  nothing is cut (`no_victim`: the engine lets go of memory and runs its reclaims; log line with the
  unattributed bytes; status memory.no_victim). Without per-check figures at all (no threadmem, no
  lr-alloc) the memory policy (`memory_victim`) still chooses, as before.
- Shared lane's limit, auto: max(min(0.4 RAM, 0.6 soft), min(soft, 0.6 RAM - the idle footprint)):
  36 GB on the 64 GB VMs (was 24; fa81dd9dc4ca needs ~33 GB).
- Exit with no check running (soft/hard limit, `released_for_exit`): the engine is asked to let go
  first, then 2 s and any queued reclaim of a given-up check (<= 30 s), then the trim; the exit only if
  still over. rc9i 10:21:26 left 1.0 s after giving up a 51 GB check whose reclaim was under way.
  Such an exit is idle (cuts no running check); with requests waiting it is also counted in
  memory.exits.idle_waiting and the log says how many run in the next server. Waiting requests are
  struck as memory suspects at an exit only if staged or their own peak was >= 256 MB (with lr-alloc).
- Tests: live_bytes.rs (heavy 33 GB check beside two others, one attempt; no victim that holds
  nothing, largest goes; exit waits for memory); e2e.rs tests of projections rewritten for the
  hard-limit rule.


rc9k (on rc9j a9c2490): rc9j soaks. lf-bench-9: footprint over the hard limit 16 times with no cut,
51 GB "unattributed". lf-bench-3b: the kernel killed the server at 58.3 GB anon RSS on a 63.2 GB VM.
- Unattributed memory, read: the 51/47.6 GB samples follow abort cuts (the cut check left the running
  set and its tag figure was dropped while its memory was still freeing). The steady 0-8 GB is
  untagged live blocks (released tags, finished checks' leftovers, pages of exited threads: 3.6-8.6 GB
  abandoned live) + free blocks in pages in use (1.3-2.8 GB) + uncarved/glibc (~1 GB). Status
  memory.unattributed now breaks it down (untagged_live, free_in_use, abandoned_live, glibc, not_live).
  A stopping check's live count (`stopping_bytes`) and a cut check's tag until it ends or drops under
  16 MB (`ending`, at most TEARDOWN_WAIT) count as tearing down, not unattributed.
- (a) Solo limit = min(configured, hard - idle base - what the shared lane holds); shared checks start
  beside a solo check only while idle base + running own < hard.
- (b)/(e) Limits from MemTotal at the start (`Config::clamp_to_machine`): soft 0.60, hard 0.70, abort
  0.80 of it, the file's value only where lower (0: the fraction; idle 0 stays off); abort at most
  MemTotal - max(3 GiB, 5%) - 1 GiB, the others 1 GiB apart under it; margin min(4 GiB, (RAM-abort)/2,
  cap-abort). One log line gives the effective values. 63.2 GB: 37.9/44.2/50.6 + 4 = 54.6 GB.
- (c) Over the hard limit with no other victim, the solo check that holds the most is cut (`solo_culprit`).
- (d) see unattributed above.
- (f) A check is stopped at its own limit less own rate x (poll + growth_stop_s), at most limit/8;
  growth_stop_s is the median measured time checks stopped at their limit went on growing (log line
  "stopped at its own limit ... it went on to ..."), 0.25 s before any. Polls every 50 ms near a limit
  (a check at 3/4 of its lane's limit, or the footprint within 4 GiB of hard).
- (g) At a crash with the footprint >= RAM/2 and own figures for all checks (the kernel's OOM killer),
  only checks whose own peak reached max(256 MB, 5% RAM) are suspects; suspects run smallest peak first.
- (h) Victim: a check being stopped or given up that still holds more counts as "larger" (the quarter
  rule). Before, cancelled checks were left out of the comparison, so a 3.0 GB check (fa81dd9dc4ca,
  lf-bench-3b) could pass for the largest beside a cancelled check that went on growing past 41 GB:
  the path the code allowed; the 3b log line of that cut would confirm it.

drainidle (on rc9k 3ce81a6): rc9j lf-bench-2 left 60 s into a held-memory drain (admission held 120 s,
given-up checks holding 12 GB) and cut 5 running checks. The drain `police_held_memory` starts
(Drain::no_cut) never cuts a running check: past memory_drain_s it waits, the running checks finish
or are stopped by the hard and abort limits only, and the server leaves when none runs (an idle exit;
it ends early if the footprint gets back under the soft limit). The opt-in soft-limit drain
(memory_soft_drain) and the stall drain keep their deadline.
- given_up_held_bytes (rc9j lf-bench-2: 5.1 -> 12.85 GB with given_up 0, following a running check's
  growth): an ended given-up check stayed counted as its bytes at its end less what the footprint had
  fallen by since, so its figure came back as the footprint grew, until an idle poll. With lr-alloc it
  is now the allocator's live count of the tags of checks given up now (less what is in the idle
  base), nothing else; leftovers of ended ones are `ending` or unattributed.

reserve (on rc9k-drainidle 8e71fe9): rc9k lf-bench-3b, 3 timeouts/kills where stock answered: the
largest-first rule cut heavy checks again and again (fa81dd9dc4ca 7x, 92ea48271bf6 3x) while small
newcomers ran, and solo checks were "killed" for 24 h at 30.5/25.8 GB, under their own limits,
because of neighbours. Progress-preserving reservations:
- granted = max(need x 1.1, default) <= room (hard - idle base); need is the peak of earlier runs (x2
  when stopped growing); default = min(1 GiB, room / (2 x concurrency)). reservation = max(granted,
  own). With lr-alloc, a check starts only if sum of reservations + stopping + ending + given-up +
  its granted <= room (one always starts with nothing running); forced retries too.
- Victim at hard/abort (`victim_by_reservation`): the most recently started check over its granted
  reservation; else the most recently started. Never the oldest within its reservation, never a solo
  check within its own limit while others run, never one under victim_size (gives nothing back). At
  abort, failing those, the most recently started that holds a share (beats an OOM).
- "killed"/24 h quarantine (retry mode) only for a check alone, nothing else running, over its own
  limit (`alone_over_own_limit`). A solo check at its limit while others run runs on (no admission
  beside it; hard/abort apply), and is the culprit once alone.
- Solo limit = hard - idle base (configured if lower), raised to the earlier runs' peak if that fits
  under abort - idle base; no longer lowered by the shared lane's holdings.
- A running check's limit never drops: stop_at = max(stop_at, lane limit now), and it is the limit
  enforced. rc9k soaks' "own peak over stop_at with no overshoot line" (a62475d0ef7c 40.9/24.9,
  5b35e 31.8/18.4, b14a77a 46.3/27.4, 1cbd7a 44.2/27.2 GB): stop_at was the limit at the start
  (lowered by a high idle base or the shared lane's holdings) while the limit enforced later rose;
  18b72c92a0fb "holding 45 GB at its 42 GB limit": the rc9k solo limit fell under it as the shared
  lane grew. Both gone with stable, non-decreasing limits.
- growth_stop_s starts at 0.25 s (was 1.0 s): a guess cut a check rising to 33 GB under 35 GB.
