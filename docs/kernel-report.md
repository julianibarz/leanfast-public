# Rust kernel (nano-lean) for leanfast: evaluation and first piece

2026-11-29. Subject: nano-lean v0.4.4 at a9f57bb, read before building (`kernel/AUDIT.md`), against the
pinned Lean 4.33.1 toolchain library (Init, Std, Lean; no Mathlib in this container). The container's
4 cores were shared with other agents the whole time (load average 4 to 12), so CPU seconds are the
reliable figures here and wall times are upper bounds. Every number names the command that produced
it; paths: `NL=/home/claude/build/nano-lean-target/release/nl-fast`, `TC=/home/claude/tc/lean-4.33.1-linux`,
`B=/home/claude/build/lf-kernel-target/release/lfk-bench`, `M=kernel/scripts/measure.py` (wall, CPU, peak RSS).

## Summary

- nano-lean reads our 4.33.1 `.olean` files as they are. No export file is needed.
- On Init+Std+Lean it needs about 8 times less kernel CPU than the official checker (153 s against
  about 18 s for the same 203,120 declarations), 4.7 times less including its own loading. Both kernels
  accept every declaration; no disagreement was found.
- nano-lean has no way to keep a library loaded and add declarations to it. A 197-line patch adds that,
  and the crate `kernel/` (`lf-kernel`) builds on it: one new declaration is checked in a median of
  0.25 ms against a loaded library of 186,000 declarations, the same as against one of 37,000.
- The kernel is typically 0.5% of a check and up to 60% on proof-by-computation files. The larger
  gain from this design is parallel checking and caching, not raw kernel speed.
- `debug.skipKernelTC` is all-or-nothing and unsafe to leave on while code from the file can run; see
  section 6 and the decisions at the end.

## 1. Does it build, and what does it depend on?

Yes: cargo and rustc 1.97.1 (its `rust-toolchain.toml` pins that), `-j 2`, offline, no network namespace.

    python3 -I $M /home/claude/build/nl-build.sh --bin nl-fast
    Finished `release` profile in 2m 02s; wall 122.3 s, CPU 179.4 s, peak 783 MiB

164 crates in its lock file, all from crates.io, 129 compiled on x86-64 Linux. Direct dependencies:
unbound, logos, lalrpop(-util), offsides, serde, serde_json, thiserror, sha2, blake3, num-bigint,
num-traits, num-integer, rustc-hash, bumpalo, hashbrown, smallvec, mimalloc, indicatif, olean-export,
memmap2, postcard, memchr, libc, clap, toml, notify. Two build C code (blake3, libmimalloc-sys). The
`.olean` reader is a separate crate by the same author, olean-export 0.6.0. Most of the list serves
the command-line tools; the checking path needs about twenty of them (estimate from reading, not a
trimmed build).

## 2. Does its `.olean` reader accept Lean 4.33.1?

Yes. olean-export states support for Lean 4.26 to 4.35 and refuses other versions.

    cd /home/claude/build/run; unshare -n env -i PATH=/usr/bin:/bin LEAN_PATH=$TC/lib/lean \
      taskset -c 0 $NL --olean Init -j 1        # 59,433 declarations, 0 failures, 12.5 s
    ... LEAN_PATH=$TC/lib/lean:/home/claude/build/all $NL --olean All -j 1   # All = import Init, Std, Lean
                                                 # 171,002 declarations, 0 failures, 0 fallbacks

Limits of the reader, from the source: it leaves out unsafe and partial constants; it refuses a
bound-variable index of 32,766 or more, a number literal over 65,536 digits and a projection index over
65,535. One behaviour that matters to us: its "export everything" follows lean4export and drops
auxiliary constants (a name part starting with `_`) that nothing exported mentions: 32,118 of the
203,120 constants here. A later file can mention them (first hit: `imp_self._simp_1`), so our loader
exports all of them.

## 3. Speed and agreement against the official kernel

`bin/leanchecker` is the official tool. `leanchecker --fresh MOD` replays every constant of one module's
import closure into an empty environment, on one thread, and stops at the first failure. `leanchecker
MOD...` replays each module over its imports, one task per module (the only parallel mode; it
re-imports for every module). It needs `lean` on `PATH`.

| Run | Declarations | Wall | CPU | Peak memory | Load from others |
|---|---|---|---|---|---|
| Official, `leanchecker --fresh -v All` | all constants | 154.3 s | 153.6 s | 1,620 MiB | about 1.5 |
| Official, `leanchecker Init Std Lean` (tasks on 4 cores) | all, per module | 499 s | 794 s | 5,001 MiB | 8 to 10 |
| nano-lean, `nl-fast --olean All -j 1` on one core | 171,002 | 26.8 s (load 11.2, check 15.5) | 26.6 s | 1,226 MiB | about 1 |
| nano-lean, `nl-fast --olean All -j 4` | 171,002 | 12.5 s (load 5.9, check 6.5) | 32.5 s | 1,279 MiB | about 1 |
| lf-kernel, `LFK_VERIFY=1 $B load $TC/lib/lean Init Std Lean -j 1` on one core | 203,120 | 45.7 s (load 15.6, check 29.9) | 32.9 s | 1,244 MiB | 8 to 9 |
| lf-kernel, same with `-j 4` | 203,120 | 61.3 s | 40.5 s | 1,282 MiB | 9 to 12 |

- Same input, one core: the official kernel takes 153.6 CPU-s; the patched nano-lean inside our loader
  takes 32.9 CPU-s, of which about 15 is loading (`$B load` alone: 15.0 to 15.3 CPU-s) and about 18 is
  checking. That is 4.7 times less in total and about 8 times less kernel time. On the smaller
  lean4export-style set the check alone is 15.5 s (9.9 times less than 153 s).
- With 4 threads at low load nano-lean's check phase went from 15.5 s to 6.5 s. My own 4-thread runs
  happened under a load of 9 to 12 and show no gain; treat the parallel speedup as not measured.
- Agreement: the official checker exits 0 in both modes; nano-lean accepts all 203,120 declarations
  (0 failures, 0 gave up) and all 171,002 through its own tool. No declaration is accepted by one and
  rejected by the other. The reject side was compared only on one hand-made case (section 6).

## 4. Checking a few new declarations against a loaded library

What nano-lean offers:

- `--olean MOD --declaration X` loads only what X needs of the proofs, but still decodes every module's
  tables on each call: `taskset -c 0 $NL --olean All --declaration Std.DHashMap.Raw.get?_eq_some_getD`
  took 7.1 s wall, 5.5 CPU-s, 597 MiB for a check of 0.65 ms.
- A cache of accepted declarations keyed by dependency closure (`--cache FILE`), tied to one loaded store.
  Its watch tool rebuilds the whole store every cycle and relies on that cache.
- No function adds a declaration to a loaded store.

What the patch and `lf-kernel` give (library loaded once, then calls):

    $B replay $TC/lib/lean Std.Data.DHashMap.RawLemmas -j 1 --batch 1 --repeat 2 --extra "$(cat extra-...txt)"
    library: 185,888 declarations (2,034 modules), rss 907 MiB
    1,202 calls of one theorem each: median 253 µs, p90 0.53 ms, p99 0.85 to 0.93 ms, max 3.3 to 6.0 ms
    total 0.36 s = reading and keying 0.12 to 0.13 s + kernel 0.23 s; all accepted

    same module over its imports only (37,327 declarations): median 241 to 277 µs, total 0.34 to 0.40 s
    Lean.Elab.Structure over 202,714 declarations: 380 calls, median 78 to 81 µs, total 61 ms

So the cost of a call does not depend on the size of the library. One batch of all 1,202 theorems
with 4 threads took 184 ms at a load of 4.6, of which 86 to 94 ms is the single-threaded read.

Loading the library once: 15 CPU-s for 203,120 declarations (wall 15.6 to 30.7 s under load; nano-lean's
own tool loaded the smaller set in 5.9 s wall with 4 threads at low load), 1.05 GB resident afterwards.

Mathlib, as an estimate (Mathlib is not in this container): the author's published run checks 718,000
Mathlib declarations in 57 s on one core with a 7.5 GB peak. Scaling our load by `.olean` size (1.7 GB
here, 5.9 to 7.5 GB for Mathlib) gives roughly 55 to 65 CPU-s to load once and 4 to 5 GB resident. A
call should cost the same as here, since lookups are hash probes. Leaving theorem proofs out of the
loaded library would cut the memory considerably; olean-export supports that, I did not measure it.

Sharing: the loaded library is immutable and is read by any number of threads without locks. Each
scope (one file being checked) owns the declarations it adds; each worker thread owns its kernel
tables. lf-kernel takes no lock; nano-lean's check path takes none; olean-export takes locks only
inside its reader pool while a library loads.

## 5. How declarations get from Lean to the kernel in one process

| Route | Cost | Remarks |
|---|---|---|
| (a) Lean writes export text in memory, Rust parses | Estimate: about 2 ms per declaration in Lean (lean4export needs 1,526 s for Mathlib by the author's figures), plus parsing | Lean-side code to maintain; costs more than the check it feeds |
| (b) Rust reads the `Declaration` objects directly | Measured: 77 µs per theorem including the closure key (93 ms for 1,202), 45 µs per constant on `Lean.Elab.Structure` | Needs the object layout of this Lean version (the same knowledge the `.olean` reader has, since `.olean` files hold these objects). No reference counting; objects must only stay alive during the call |
| (c) Lean writes a small `.olean`, Rust reads it | Not measured: a file round trip per batch | The reader builds its tables per load and cannot extend a store, so the patch is needed anyway |

Recommendation: (b). It is implemented in `kernel/src/lean.rs` and `read.rs` and tested against the
importer's own reading of the same files. The layout must be re-verified for every Lean version; the
library reports the Lean commit it was built by, which the server should compare with its own.

## 6. What `debug.skipKernelTC` changes

From `Lean/AddDecl.lean`, `Lean/Environment.lean`, `kernel/environment.cpp`, and an experiment
(`/home/claude/build/q6/skip.lean`, run with the pinned `lean`):

- Skipped for axioms, definitions, theorems, opaque constants and mutual definitions: everything the
  kernel does. That is the type check, and also the checks before it: name not yet declared, no
  duplicate universe parameters, no free or meta variables. Kernel diagnostics are not collected and
  the term is not maximally shared. Experiment: `theorem bad : False := True.intro` added this way is
  accepted silently, and `#print axioms` reports that it depends on no axioms.
- Not skipped: inductive types and `Quot`. `add_inductive` takes no such flag, so the C++ kernel still
  checks every inductive type and generates its recursors (experiment: a non-positive type is still
  rejected). So only the four plain kinds can go to another kernel; inductive types stay with stock.
- Still running: `warnIfUsesSorry`, the "type checking" profile entry, and every kernel call the
  elaborator makes itself (`Meta.isDefEq` fallbacks to `Kernel.isDefEq`, `whnf`, `decide`'s kernel
  evaluation). Experiment: `example : 2 + 2 = 5 := by decide` still fails. These calls run against an
  environment that may contain unchecked constants.
- Downstream: `#print axioms` reads the kernel environment and works, but trusts whatever is in it.
  The compiler skips a declaration only "if the kernel errored", which no longer happens: an ill-typed
  definition is compiled and can be run. Experiment: `def five : Nat := "five"` compiled, and
  `#eval five` printed `0`. Running ill-typed code is undefined behaviour inside our one process.
  `native_decide` proofs use `Lean.ofReduceBool`, which nano-lean does not implement: it cannot accept
  them. `by rfl` and unfolding in the elaborator are unaffected.
- Limits differ: the stock kernel enforces `maxHeartbeats` and `maxRecDepth` and reports
  "(kernel) deterministic timeout"; nano-lean has its own step and memory budgets. A declaration that
  stock refuses for resources can be accepted by nano-lean. That is a verdict that differs from CI.
- Reporting a late rejection: stock reports a kernel error at the `addDecl` call's syntax, with the
  kernel's own text, and replaces the declaration by an axiom. nano-lean's texts are different
  ("declaration type mismatch" without the terms). Re-running the command with the stock kernel, as
  the design says, is the way to get the exact message at the exact position.
- Lean already uses the option internally for realized constants (`Environment.realizeConst`).
- An alternative that needs no second kernel: `Kernel.Environment.addDeclCore` is a pure function, so
  the stock kernel itself can check declarations in parallel on environment snapshots. It gives the
  parallelism and exact messages, not the 8 times.

## 7. How much is there to win?

    python3 -I kernel/scripts/elab_profile_sweep.py $TC/bin/lean /home/claude/leanprover/lean4/tests/elab \
      /home/claude/build/q7/sweep.jsonl 120      # all 3,073 files once with `lean --profile`, one at a time

"Type checking" is Lean's profile entry for the kernel. Times were taken under load; shares are
against the file's wall time.

- All files: 174.8 s of 2,890 s (6.0%). Median file 0.5%, 90th percentile 7.8%.
- The twenty slowest files: median 1.9%, mean 14.4%, together 54.3 s of 397 s (13.7%).
  Most are slow in tactics or elaboration (`cbv_string_split` 62 s with 3% kernel, `structInstFast`
  33 s with 2%).
- Worst cases are proofs by computation and large generated proof terms: `cbv_annotations3` 11.5 s of
  18.1 s (63%), `grind_indexmap` 8.5 s of 14.6 s (59%), `grind_indexmap_trace` 10.6 s of 34.1 s,
  `omega.lean` 4.9 s in a 4.4 s run, `498.lean` 87%. Twelve files spend more than 2.4 s in the kernel.
  In these the kernel runs on one thread, one declaration after another, so it is the critical path.

So: on a typical file an 8 times faster kernel saves about half a percent. On the heavy tail it can
remove a third to a half of the time, and parallel checking removes the sequential chain.

## 8. The crate: `kernel/` (`lf-kernel`)

- `Library::load(search, roots, jobs)`: reads the modules once (every constant), immutable afterwards.
- `Library::scope()`: the declarations one file adds. `Scope::check(items, options)` reads a batch,
  checks it on `options.threads` threads and returns one `Outcome` per item: `Accepted`, `Rejected(text)`,
  `GaveUp(text)`, or `Held` for constants given without a check. `Item::Check(obj)` is a `Lean.Declaration`
  (axiom, definition, theorem, opaque); `Item::Given(obj)` is a `Lean.ConstantInfo` that stock already
  holds (an inductive type with its constructors and recursors, in one batch).
- `Scope::add` + `Scope::worker()`/`Worker::check` are the same in two halves, for a server that runs
  the jobs on its own threads. A one-thread batch runs on the calling thread; a proof too deep for that
  stack is retried on a 256 MiB stack.
- Every outcome carries a 32-byte closure key (BLAKE3 over the declaration's structure, in which
  constants of the scope appear as their keys and library constants as names, plus the library's
  identity). `Options::known` lets the caller skip declarations whose key it has already seen accepted;
  the caller owns that set.
- Gave up, by design: unsafe and partial definitions, mutual definitions, inductive declarations,
  free or meta variables, oversized literals and indices, a spent budget, a kernel panic, and anything
  that mentions a constant the scope did not take.
- Tests (`kernel/scripts/cargo-offline.sh test --release`, 16 pass in 1.8 s): hand-built Lean objects
  for accept, reject and gave-up cases (wrong statement, wrong type, non-proposition, unknown constant,
  loose variable, redeclaration, universe parameters, literals beyond 64 bits, names the library only
  mentions); four library modules replayed over their imports (all accepted); what a scope reads compared
  node for node with nano-lean's own importer on two modules; 300+ real proofs renamed (accepted), given
  the statement `False` (all rejected) or stripped of universe parameters (all rejected); same verdicts
  and keys for 1 to 3 threads and any batch split; three scopes on three threads at once.
- Setup: `kernel/scripts/prepare-nano-lean.sh` puts the pinned source plus the patch under
  `kernel/third_party/` (not committed); `kernel/Cargo.lock` is committed.

## 9. Not done, not verified

- Never run inside a Lean process. The objects in the tests are `.olean` files mapped at their own
  addresses (the same layout as live objects) and hand-built ones. A big number allocated by a running
  Lean, and the calling convention from Lean, are untested.
- Mathlib: nothing measured; the figures in section 4 are estimates.
- Parallel speedup of the wrapper: not measurable under the load here.
- The official kernel and nano-lean were compared on rejections for one case only. Broken declarations
  were checked against nano-lean alone.
- The closure key was tested for stability and sensitivity, not reviewed as a security boundary.
- Reading a batch is single-threaded and costs about a third of the kernel time; not optimised.
- The stock kernel's resource limits are not reproduced (section 6).
- A statements-only library (less memory) and a trimmed dependency list are not built.

## 10. Decisions for the lead

1. Accept a patched copy of nano-lean (197-line patch, to be carried across upstream updates), or ask
   upstream for a layered store.
2. Which commands may run before the kernel has answered. Anything that executes code from the file
   (`#eval`, `run_cmd`, `native_decide`, new macros and tactics) must wait for the verdicts of what it
   uses, or the file must fall back to stock checking from that point.
3. What to do near stock's `maxHeartbeats`: accept the difference from CI, or send long-running
   declarations to stock as well.
4. Whether the first step should instead be the stock kernel in parallel (section 6, last point):
   exact messages and limits, no third-party code, less speed.
5. Library memory for Mathlib: full proofs (estimated 4 to 5 GB) or statements only.
6. Who owns the set of accepted keys and what the library identity is (now: Lean commit plus module
   names, sizes and modification times; the server's own dependency generation is better).
