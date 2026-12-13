leanrt archive: rc-p7-once-nat-kc5-reclaim11 = reclaim8's libleanrt (refs 937acd6b, unchanged) with reclaim11's libleancpp pair
(plain 9eed0d80, native e47cb9b6): interp-cancel2 + interp-unwind + kernel-cancel + emap-teardown.
Copied from /mnt/project-files/runtime-design/bin/rc-p7-once-nat-kc5-reclaim11. Runtime notes follow.

Release candidate rc-p7-once-nat-kc5-reclaim11 = reclaim8's libleanrt files, byte for byte (refs 937acd6b / no-refs
6f13692f), with a new libleancpp pair: interp-cancel2 + interp-unwind + kernel-cancel + emap-teardown
(plain 9eed0d80 / native e47cb9b6). runtime/docs/kernel-cache.md section 2h, reclaim.md sections 19 and 20 (leanfast
branch emap-teardown, on kernel-cancel bfb2583). Supersedes reclaim11b (kernel-cancel alone: 3d7810f6 / b9434570).
=====================================================================================================================
RELEASE: rc-refs-free-tasks-p7-once-nat-kc5-reclaim11/libleanrt.a  937acd6bbd2db8c5 (reclaim8's, unchanged)
    with libleancpp.a (kcache v5 + reclaim H1 + H16 + marker + interp-cancel + interp-cancel2 + interp-unwind
    + kernel-cancel + emap-teardown)                                                                 9eed0d80
    or native/libleancpp.a (the same with the server's native interpreter 05a91950 + interp-cancel2 + interp-unwind:
    member 16be32ee, reclaim9's)                                                                      e47cb9b6
  LF_STATIC_LEAN=1 LF_LEANCPP_ARCHIVE=$PWD/native/libleancpp.a LF_LEANRT_ARCHIVE=$PWD/rc-refs-free-tasks-p7-once-nat-kc5-reclaim11/libleanrt.a
  (keep the file name libleancpp.a: lean_text.ld matches it by name). No-refs variant:
  rc-free-tasks-p7-once-nat-kc5-reclaim11/libleanrt.a 6f13692f2de7af7a. Features, lists, hot.syms, keep.syms,
  replaced.syms, logs/build{1,2}-*.log: reclaim8's. No libleanrt change was needed (the change is in member
  kcache_hot.o of libleancpp.a, crate lr-kcache, built by build-leancpp.sh).
Check before use: ./check-stage.sh .   (new: also checks emap-teardown; reclaim11b's stage fails that check)

The server's problem (T250 soak, rc9s/rc9t): 10 of 17 symbolized heavy give-up stacks sat in leanrt_kc_emap_free <-
~state <- ~type_checker <- environment::add_theorem <- elab_add_decl <- Lean.addDecl (or in lr-free's free_loop under
it): the kernel's caches dropped entry by entry, a dec cascade of tens of millions of objects (148 s of CPU for one
36.5 GB check). The forced stop parked the thread there, and its frames rooted ~1.9 GB of MT residue. With
kernel-cancel the kernel throws within ~1 ms of a cancel, and this teardown is the whole remaining delay.
Fix (libleancpp member kcache_hot.o only, lr-kcache EMap::drop_refs): a map of >= 1024 entries asks
  lf_check_cancelled(lean_task_check_get()) (weak, GOT loads; build-leancpp.sh and check-stage.sh check they stay
  weak) before its first entry and every 1024 entries. Once the check is cancelled it stops and drops only its
  references to objects that were MT at their insert (recorded at insert from the headers of k1, k2, v), then frees its
  arrays: the thread leaves the destructor within ~1024 entries and reaches no free-side park point there. The ST
  objects left with a count too many are the check's tag's, unreachable from other threads; the tag reclaim frees
  them. Not cancelled (or no embedder, tag 0): the stock cascade, same order, same frees.
  LEANRT_KC_TEARDOWN=mt (default) | skip (drop no MT refs either) | full (never ask: the stock teardown); any other
  value aborts.

Checks [M, this container, 4 shared cores]
  Harness (static lean + C host: dedicated thread with check tag 77 runs Kernel.Environment.addDeclCore of a twin-primes
    `decide` (n = 800, 2.2-2.5 GB of kernel state); reclaim 1 s after the thread is done):
                                                   before (3d7810f6 / 065b4cb1)     this stage
    no cancel: teardown                            370-454 ms                       375-452 ms (unchanged)
    cancel at the teardown's start -> out          306-484 ms                       1-5 ms
    kernel-cancel 4 s into the kernel -> returns   276 / 300 / 455 ms               2 / 3 / 3 ms
    cancel + give-up 200 ms later (engine grace),  parked in the teardown,          out in 5 ms, no park,
      1M MT strings held + MT decl (8 MT lists)    residue 72.7 MB (MT 61.5 MB)     residue 1.2 MB (MT 6017 blocks)
    (LEANRT_KC_TEARDOWN=skip: out in 1 ms, residue 5.8 MB.) Reclaim of the abandoned tag: 1.19-1.61 GB in 150-280 ms.
  tests/kernel-cancel.sh: ok on plain and native; part B `#print axioms` returns 18 ms after the cancel (reclaim11b:
    272-317 ms, the teardown). tests/interp-unwind.sh 3 cycles: ok, plain and native.
  Speed gate, callgrind Ir, same host and libleanrt, 3d7810f6 (reclaim11b) -> 9eed0d80:
      kdecide.lean                      13420758367 -> 13457001585 (+0.27%)
      bench_mvars.lean                   3919655066 ->  3928219339 (+0.22%)  hash 84391560000, heartbeats 5251037 both
      interp_search.lean (FUEL 150000)  59757027195 -> 59757507833 (+0.001%) (999999834, 662694) both
    (logs/callgrind.txt). Cost: the insert's header test and one poll call per 1024 entries of a large map.
  link/test.sh 150 on reclaim8's source (aa0e2c6, its list.txt, LEANRT_BASE leanrt-p6) with LEANRT_LEANCPP =
    libleancpp.a and = native/libleancpp.a (rc-refs-.../test.log, test-native.log): 34/34 check lines the same as
    stock (heartbeats included), compare.py 150 files: 149 same, 0 different, no_grind_constProp.lean
    nondeterministic (in stock itself).
  Suites: lr-kcache lib (incl. emap::tests::drop_refs_order_and_cancel) and tagmem; lr-free diff; lr-alloc stress,
    purge, park, burst (stock), tags, reclaim, reclaim_park, reclaim_count, idle, trial (reclaim), route: all ok.
  build-leancpp.sh twice (CARGO_JOBS 2 and 3, from `git archive` of the commit): 9eed0d80 both (logs/build-leancpp.log,
    build-leancpp-2.log); build-native.sh twice: e47cb9b6 (member 16be32ee) both, the server's 05a91950 reproduced
    first (logs/build-native.log).
Not done here: the engine end-to-end run and the server's workload. A teardown that is not cancelled is not faster
  (orders, prefetch, bulk free and an arena were measured or ruled out: kernel-cache.md section 2h). Cancel and give-up
  at the same instant (no grace) can still park inside the one dec cascade in flight. Found, not fixed (lr-alloc): a
  reclaim run right after a dedicated thread of the tag exits misses that thread's pages being torn down (553-1485 MB
  kept until a later reclaim; reclaim.md section 20); the engine's checks run on pool workers, which do not exit.
