# `decide` in parallel: what is on, and what was tried and rejected

## On (branch `decide-par`, `LEANFAST_DECIDE_PAR=1` with `LEANFAST_DECL_CACHE=1`)

- The kernel's check of a `decide` proof runs on a task beside the evaluation (`Engine.launchPiece`).
  A declaration is split at its closed `of_decide_eq_true` subterms (`DeclCache.splitCheck`); the
  declaration's own check then waits for those pieces.
- The kernel-beside-evaluation overlap for a bare `theorem/lemma/def/instance … := by decide` is on by
  default (`decideSpec`, `LEANFAST_DECIDE_SPEC`). It does not need the declaration cache. Its worker is told
  to stop when the stock tactic fails, when the check is cancelled and when the check ends, and is waited for
  250 ms at most then (`specStopWaitMs`). The kernel reads that token; code the kernel runs through
  `Lean.reduceBool`/`Lean.reduceNat` runs in the interpreter, which reads it only with
  `lean-819816b-interp-cancel.patch` (a runtime stage; branch `spec-cancel` has it under `embed/runtime/`) (`tests/test_spec_cancel.py`; stock's `decide` can stop at
  an irreducible constant that the kernel unfolds into such code). The `launchPiece` tasks of
  `LEANFAST_DECIDE_PAR=1` follow only the command's own token.
- Every scenario's output and exit code equal stock's (`tests/scen/decide_par.txt`,
  `tests/scen/decide_eval.txt`).

## Rejected: the evaluation in pieces (branch `decide-par-eval`, 86a053c, `LEANFAST_DECIDE_PAR_EVAL=1`)

Idea: Meta's `whnf` caches every closed term it reduces (`useWHNFCache`, keyed by the term and the
configuration, used only when `canUnfold?` is none). The independent closed parts of the instance were
reduced first on pool tasks, each from an empty cache:
- a bounded `∀` over `Nat` with a literal bound gives `H k True.intro` for each `k`;
- a conjunction gives its two sides.
The caches were merged, and stock's `whnf` of the whole instance then ran over them.

The values come out right, and the work is fast. On a synthetic 115-value bounded `∀`:
- stock's `whnf` takes 583–746 ms and 7684k heartbeats;
- the pieces take 9888k heartbeats and about 1040 ms of CPU;
- the whole over the merged caches takes 32–114 ms and 185k heartbeats;
- 59384 of its 59741 entries came from the pieces.

The limits do not come out as stock's. A run that passes where stock fails is a wrong accept, so the
switch stays off.

- **Recursion depth.**
  - The rule: the pieces get a limit L from depth 0, and the whole over the cache must fit in `m - L`.
    This does not bound stock's depth.
  - `tests/scen/decide_eval.txt`: stock needs `maxRecDepth 398`, but the fast path passes at 397 and
    also at 396, 394, 392, 390, 385 and 380.
  - The cause: how deep stock goes inside a part depends on the entries its own earlier reductions left
    in the cache. Parts reduced from an empty cache do not reproduce that. No bound was found short of
    running stock.
- **Heartbeats, fallback.**
  - With `LEANFAST_DECL_CACHE=1 LEANFAST_DECIDE_CACHE=1` as well, stock's tactic after a fallback times
    out at `maxHeartbeats 7710`, where stock passes (stock's margin there is about 26k).
  - This happens even with the Meta and Core caches put back and the heartbeat count reset.
  - The cause is not established. The suspicion is that heartbeats count allocations, and the saved
    copies of the caches change what stock's run allocates (shared nodes are copied, not updated in
    place).
- **Heartbeats, charge.**
  - The pieces' heartbeats (9888k) are not stock's (7684k), and stock's count depends on the order of
    reduction.
  - No charge equals stock's. That matters wherever something follows `decide` in the same declaration.
- Notes for anyone trying again:
  - `SavedState.restore` keeps the caches. A fallback must put the Meta and Core caches back, or stock
    passes on the parts' entries.
  - `maxRecDepth` and heartbeat exceptions are runtime exceptions; catching them needs
    `tryCatchRuntimeEx`.

## The kernel side (twinsThrough114: kernel 5.19 s, evaluation 4.45 s, stock profile)

The kernel side is now the larger half. Faster evaluation alone cannot bring the file below about 5.2 s.

- **Splitting the kernel's check without changing the proof term: not possible.**
  - The kernel checks one declaration at a time, with one type checker.
  - The term is one `of_decide_eq_true` of one instance.
  - Type checkers share no cache.
- **A kernel patch: not started.** It would add a cache of closed `whnf` results shared across type
  checkers, so the pieces could be checked in parallel by separate checkers and the whole would find
  them.
- **Per-value proofs combined by a lemma: not equal to stock.** It changes the term:
  - `#print` and the declaration's value differ;
  - auxiliary constants are added to the environment;
  - stock's errors still need stock's run.
- The Rust kernel (`docs/kernel-report.md`) is the other route.
