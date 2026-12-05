Release candidate rc-p7-once-nat-kc5-reclaim8 = rc-p7-once-nat-kc5-reclaim5's libleanrt (what the server runs,
abe36b30 / source 8d3a05f) + reclaim8 (branch reclaim8, aa0e2c6, one commit on 8d3a05f; it does NOT need
reclaim5b/6), paired with reclaim7's libleancpp pair (interp-cancel2: 82935cdd / native 519b88d7, byte for byte).
runtime/docs/reclaim.md section 16 (on branch runtime, 0f99898: the same change ported onto reclaim5b..7).
=====================================================================================================================
RELEASE: rc-refs-free-tasks-p7-once-nat-kc5-reclaim8/libleanrt.a  937acd6bbd2db8c5 (full sha256 in SHA256SUMS)
    with libleancpp.a (kcache v5 + reclaim H1 + H16 + marker + interp-cancel + interp-cancel2)  82935cdd
    or native/libleancpp.a (+ the server's native interpreter 05a91950 + interp-cancel2)          519b88d7
  LF_STATIC_LEAN=1 LF_LEANCPP_ARCHIVE=$PWD/native/libleancpp.a LF_LEANRT_ARCHIVE=$PWD/rc-refs-free-tasks-p7-once-nat-kc5-reclaim8/libleanrt.a
  (keep the file name libleancpp.a: lean_text.ld matches it by name). No-refs variant:
  rc-free-tasks-p7-once-nat-kc5-reclaim8/libleanrt.a 6f13692f2de7af7a. Features, lists, hot.syms, replaced.syms:
  byte for byte reclaim5's; keep.syms adds lr_alloc_tag_reclaim2 and lr_alloc_tag_residue.
Check before use: ./check-stage.sh .   (reclaim7's script, unchanged; ok on this directory)

The server's problem (rc9s): each heavy give-up freed ~2 GB, gave back ~5 GB, the tag read 0, "365k blocks kept",
"0 abandoned pages swept", and ~1.95 GB went to OTHER, for good (2.0 -> 18.1 GB over 9 give-ups); the idle census
put it all on ABANDONED pages (21.44 of 21.46 GB live).
Why: those are the reclaim's own swept pages. A swept page that keeps any block the sweep may not free (an MT
block; or, before this stage, an entry of the deletion list of a thread stopped while freeing: lr-free threads it
through the headers, which looked like MT ones) is abandoned by the reclaim's teardown, and the tag's slot (with
those charges) was released into OTHER. `abandoned_swept` counts pages already abandoned before the reclaim
(0 when all the tag's heaps still exist, as on the server); no page carrying the tag is skipped.

What changed against reclaim5 (libleanrt only; no Lean-visible change)
  1. Residue accounting (lr-alloc tags.rs). A reclaim keeps its tag's slot as a residue instead of releasing it:
     new lr_alloc_tag_residue(tag) reads what is still charged to the reclaimed tag (it shrinks as those pages
     retire), lr_alloc_tag_residue(UINT64_MAX) all residues. Unchanged for the engine: lr_alloc_live_bytes(tag)
     reads 0 after the reclaim, lr_alloc_live_bytes(UINT64_MAX) (OTHER) still includes the residue (same value as
     before), lr_alloc_tag_release after the reclaim is still allowed (it keeps the residue). LR_ALLOC_RESIDUE=0:
     as reclaim5.
     New lr_alloc_tag_reclaim2(tag, out, size) (size-negotiated; lr_alloc_tag_reclaim fills only its 13 fields as
     before): links_freed, kept_{mt,rc0,link,other} blocks and bytes, kept_pages + their charge, raw_pages + charge,
     large_kept_bytes, residue (lr_alloc_reclaim.h lr_alloc_reclaim_stats2).
     LR_ALLOC_RECLAIM_CENSUS=1: one JSON line on stderr per reclaim (the tag's pages by kind and state, kept blocks
     by header class, MT blocks by Lean kind, pages by number of live blocks). Diagnostics, off by default.
  2. The sweep frees the deletion lists of stopped threads. lr-free's free loop keeps bit 0 of the count in a link
     (set exactly for an object that was single-threaded when dropped); the sweep frees such entries on small pages
     and among blocks above 2 MiB (proof: reclaim.md section 16; E1-E5 unchanged). MT-origin entries stay kept.
     LR_ALLOC_RECLAIM_LINKS=0: kept as reclaim5.
  3. Not done: MT blocks reachable only from the dead check. Design and blockers in reclaim.md section 16 (it needs
     an E3/E4 change and re-audits of H9, H10, H13; lean_mark_mt from C/C++ would have to mean "global").
  The hot object (static.c.o) changes: rloop's dec writes the new link (same instruction count per push; text
  3568 -> 3673 bytes): 118da79dd83241a8 (reclaim5: 11a006e620563b2a). Measured below.

For the engine [optional, backward compatible]: call lr_alloc_tag_reclaim2 and log kept_mt(_bytes),
  kept_link(_bytes), kept_page_bytes, raw_page_bytes, large_kept_bytes, residue; log
  lr_alloc_tag_residue(UINT64_MAX) next to OTHER (OTHER minus it is what no reclaim explains); run one heavy give-up
  with LR_ALLOC_RECLAIM_CENSUS=1 to classify the server's ~1.95 GB (365k blocks of ~5.5 KB average: large arrays or
  strings; if they are links, this stage frees them; if MT, they now stay attributed to their tag).

libleancpp.a, native/libleancpp.a, logs/build-leancpp.log, logs/build-native.log: reclaim7's files.
libleanrt (both variants, twice each): build-lib.sh from `git archive aa0e2c6 runtime` exported to two paths,
  SOURCE_DATE_EPOCH=315532800, RUSTFLAGS --remap-path-prefix=$OUT/ws=runtime --remap-path-prefix=$HOME=~,
  CARGO_JOBS 2 and 3, LEANRT_BASE = leanrt-p6 libleanrt.a (7cb9bf28, git show d2550b9:bin/leanrt-p6/libleanrt.a),
  reclaim5's list.txt files, LEANRT_LEANCPP = reclaim5's libleancpp.a: refs 937acd6b..., no-refs 6f13692f... from
  both builds (logs/build{1,2}-*.log). The same recipe on 8d3a05f gives reclaim5's abe36b30 exactly.

Checks [M, this container: 4 shared cores]
  Repro (scratch harness: a static lean whose host sets tag 77 on its threads, runs IO.processCommands with
    Elab.async, gives up at lr_alloc_live_bytes(77) >= LFR_GB, Parks the check thread, reclaims (retrying while
    RUNNING), releases, waits 3 s, trims; the same host on reclaim5's refs archive and on this one, reclaim7's
    libleancpp.a):
    K4 (#eval over a 12M-element Array of lists, stopped while freeing it):
      reclaim5: OTHER 0 -> 824 MB, 11,914,705 blocks kept, 8 of 13191 pages emptied, RSS after trim 1301 MB;
      reclaim8: OTHER 0 -> 3 MB (= residue: 57 pages, 3811 MT blocks), links_freed 11,943,001, 13170 of 13227
        pages emptied, RSS after trim 481 MB. (LINKS=0: kept_link 11.9M blocks / 286 MB, residue 823 MB.)
    K2 (6 x 3000-element list literals + `by decide`: MT environment and info trees):
      reclaim5: OTHER 0 -> 343 MB, 7,524,712 blocks kept;
      reclaim8: OTHER 0 -> 347 MB, all of it residue (347 MB, unchanged 3 s later): kept_mt 7,524,080 blocks /
        330.6 MB (ctor 6.73M / 204 MB, array 740k / 124 MB, string 54k / 2.6 MB), persistent 632, 5503 kept pages
        / 364.6 MB (353 MB of it on pages with 65+ live blocks; 6 MB on pages with <= 16), raw 35 pages / 2.6 MB,
        large kept 0. MT blocks are not freed (item 3).
    K1 (3 x decide +kernel): residue 3 MB.
  lr-alloc / lr-free / lr-kcache tests on aa0e2c6's tree: reclaim (default x2; RECLAIM_TRIMMER=1
    LR_ALLOC_PURGE_MS=0 8 rounds x2; 8 rounds; LR_ALLOC_RECLAIM_LINKS=0 LR_ALLOC_RESIDUE=0), reclaim_park,
    reclaim_count (chunks, alloc, random, no park, no park with LR_ALLOC_IDLE_COLLECT=0), tags (tags; reclaim),
    park, stress, purge (stock; stock+reclaim; + split; stock+rawseg), burst, lr-alloc lib, lr-free diff
    (stock; malloc), lr-free lib, lr-kcache tagmem: ok.
    New in tests/reclaim.rs: a slow freer (each victim hands an MT parent with 64 small MT children, each next to an
    MT pin, plus one child above 2 MiB, to a thread of a live tag that drops the last reference, pushes the
    children and holds its list across the round's reclaims, then checks every entry): 24 lists / 1560 entries
    kept per run; planted fault RECLAIM_PLANT_LINK=1 (MT entries marked ST-origin): caught, 24/24 lists (the old
    test passed with it). A residue check per round (live 0, residue > 0, release keeps it, the tag used again
    gets a new slot, OTHER >= residues; quiesced rounds: residue = its pages' charges + kept large blocks).
    idle: flaky at its final census (census_live 81-143 after everything is freed): 1 of 6 runs on 8d3a05f itself,
    5 of 19 on the reclaim8 tree; the test runs no reclaim (so no residue, no link) and no lr-free.
    lr-free diff with features stock,standalone-tasks,lr-alloc aborts the same way on 8d3a05f (not a valid set).
    The port on runtime (0f99898): reclaim, reclaim with route, route, reclaim_count, reclaim_park, tags, lr-free
    diff, tagmem: ok.
  Speed gate, callgrind Ir, lean of 8d3a05f (A) vs of the reclaim8 code (B; the same hot object as this stage),
    same lists, reclaim7's libleancpp.a:
      kdecide.lean                      A 13418627861  B 13413383801  (-0.04%)
      bench_mvars.lean                  A 3959002707   B 3954327796   (-0.12%)
      interp_search.lean (FUEL 150000)  A 59806554614  B 59805551769  (-0.002%)
    outputs equal (bench_mvars hash 84391560000 heartbeats 5251037; interp_search the same). Same binary B with
    LR_ALLOC_RECLAIM_LINKS=0 LR_ALLOC_RESIDUE=0 (cold switches, read at a reclaim): kdecide 13422422543,
    bench_mvars 3953839639. The link encoding has no runtime switch (a switch would put a load on the hot path);
    an earlier encoding (+2 instructions per push) measured +0.24% / +0.29% and was dropped.
  link/test.sh 150 on the exported source of aa0e2c6 (its build-lib.sh rebuilt the refs archive: 937acd6b again)
    with LEANRT_LEANCPP = libleancpp.a and = native/libleancpp.a (rc-refs-free-tasks-p7-once-nat-kc5-reclaim8/
    test.log, test-native.log): every check line the same as stock (34/34), compare.py 150 files: 149 same,
    0 different, no_grind_constProp.lean nondeterministic (in stock itself).
  check-stage.sh: ok.
Not done here: the engine end-to-end run and the server's workload (the census of its 1.95 GB: which class it is),
  repeated give-ups in one process, reclaim-lean.sh / reclaim-wait.sh / alloc_stop / test_teardown_stop.py /
  the kcache3 stop tests on this archive, the Helsinki-box benchmarks, wall-clock timing.
