#!/usr/bin/env python3
"""A file's own `importModules (loadExts := true)` while the engine imports other headers: stock's verdict.

  python3 tests/test_init_flag.py [ROUNDS]

Lean's initializer flag (`runInitializersRef`, Lean/ImportingFlag.lean) is process-wide:
`enableInitializersExecution` sets it, every `withImporting` clears it when its import ends, and
`importModules (loadExts := true)` throws "`enableInitializersExecution` must be run before ..." when it is
clear. The engine's imports used to set and clear it, so a header imported for another check between a
file's `enableInitializersExecution` and its `importModules` made that file fail where `lean` passes. Now the
engine's imports neither read nor write it (`Leanfast.Image.withImportingOnly`).

Each round checks two pairs, the two files of a pair at the same time, in one engine:
* `own.lean`: `enableInitializersExecution`, a pause (so that the other check's import ends inside the
  window; without the fix every round failed), then `importModules (loadExts := true)` (toolchain test
  tests/elab/instances.lean, printing one line instead of every instance), beside `importN.lean`, a header
  no check has used yet, so that the engine imports it meanwhile;
* `noenable.lean`, the same without `enableInitializersExecution`, which stock rejects, beside another new
  header.
Every answer must be stock's, in every round.

Not covered, and not exact: two files that set or rely on the flag checked at the same time (one's
`enableInitializersExecution` lets the other's `importModules` pass, one's import clears the other's flag),
and a file that sets the flag and never imports, before one that relies on its being clear. The flag is
the process's; only separate processes keep files apart there.
"""
import os, sys, tempfile
from lfharness import Engine, stock

OWN = """import Lean
open Lean Meta

unsafe def tst : IO Unit := do
  {enable}
  IO.sleep 3000
  let env ← importModules (loadExts := true) #[{{module := `Lean}}] {{}}
  let aux : MetaM Unit := do
    let insts ← getGlobalInstancesIndex
    IO.println (decide (insts.size > 0))
  discard <| aux.run |>.toIO {{ fileName := "", fileMap := default }} {{ env := env }}

#eval tst
"""
# headers that need an import of their own (none is a prefix of an earlier one's closure)
HEADERS = ["Std", "Lake", "Std.Async", "Std.Http", "Lean.Data.Lsp", "LeanIR", "Std.Do", "Lean.Server", "Lake.CLI"]
PAIRS = (len(HEADERS) - 1) // 2


def main():
    rounds = min(int(sys.argv[1]) if len(sys.argv) > 1 else PAIRS, PAIRS)
    top = tempfile.mkdtemp(prefix="lfinitflag-")
    open(os.path.join(top, "own.lean"), "w").write(OWN.format(enable="enableInitializersExecution"))
    open(os.path.join(top, "noenable.lean"), "w").write(OWN.format(enable="pure ()"))
    for i, h in enumerate(HEADERS):
        open(os.path.join(top, "import%d.lean" % i), "w").write("import %s\ntheorem t%d : True := trivial\n" % (h, i))
    want = {n: stock(n, top) for n in ["own.lean", "noenable.lean"] + ["import%d.lean" % i for i in range(len(HEADERS))]}
    assert want["own.lean"]["code"] == 0 and want["noenable.lean"]["code"] == 1, want
    eng = Engine(tempfile.mkdtemp(prefix="lfinitflag-store-"))
    bad = 0
    try:
        eng.check("import0.lean", top, timeout=600)
        for r in range(rounds):
            errs, srcs = [], []
            for k, file in enumerate(("own.lean", "noenable.lean")):
                i = 1 + 2 * r + k
                names = [file, "import%d.lean" % i]
                got = eng.check_many([(n, top, {}) for n in names], timeout=900)
                for n, g in zip(names, got):
                    if (g.get("out"), g.get("code")) != (want[n]["out"], want[n]["code"]):
                        errs.append("%s: code %s, %r; stock: code %s, %r" % (n, g.get("code"), (g.get("out") or "")[:300],
                                                                             want[n]["code"], want[n]["out"][:300]))
                srcs.append("%s %s" % (HEADERS[i], got[1].get("stats", {}).get("headerSrc")))
            print("round %d (%s): %s" % (r + 1, ", ".join(srcs), "FAIL" if errs else "ok"), flush=True)
            for e in errs:
                print("  " + e)
            bad += bool(errs)
    finally:
        eng.close()
    print("all ok" if not bad else "%d of %d rounds differ from stock" % (bad, rounds))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
