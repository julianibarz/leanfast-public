#!/usr/bin/env python3
"""What the `initialize` declarations of one check's imports register must not reach a check without them.

`lean` is one process per file and runs the initializers of the modules that file imports. An engine process
has run those of every header it has seen: their linters, attributes and options are in process-wide tables.
This test builds a library `Reg` that registers, through `initialize`, three linters (a public definition, a
private one, and one written in the `initialize` itself), an option, a trace class and two attributes (one whose `ref` is no declaration, as Mathlib's `mono`), and
checks in one engine process:

* a file that imports `Reg` gets its linters, attribute and option, as in stock;
* a file that does not import it gives stock's output (no linter of `Reg` runs), is stored, and is replayed;
* a file that does not import it and contains the name of the attribute, the option or the trace class is
  declined, but not for the name after a dot (`x.name`, `(...).name`: a field, never the attribute);
* the same checked isolated gives stock's output, never a decline;
* the same with the files in the other order, with several checks at once, and with
  `LEANFAST_FOREIGN=strict`, under which every check without `Reg` is declined once `Reg` has been loaded.

A check that runs while another check's import registers the linters starts over inside the engine and
gives stock's output too (`reruns` in its statistics, and the linters' names in `lintersRegistered`).
"""
import os, shutil, subprocess, sys, tempfile
from lfharness import LEAN, Engine, _run_stock

LIB = """import Lean

open Lean Elab Command

register_option linter.lfReg : Bool := {
  defValue := true
  descr := "the linters of the test library"
}

def lfRegLinter : Linter where run := fun stx => do
  if linter.lfReg.get (← getOptions) then logWarningAt stx "lfRegLinter ran"

private def lfRegPrivateLinter : Linter where run := fun stx => do
  if linter.lfReg.get (← getOptions) then logWarningAt stx "lfRegPrivateLinter ran"

initialize addLinter lfRegLinter
initialize addLinter lfRegPrivateLinter
initialize addLinter { run := fun stx => do
  if linter.lfReg.get (← getOptions) then logWarningAt stx "the linter without a name ran" }

initialize registerTraceClass `lfReg

initialize registerBuiltinAttribute {
  name := `lf_reg_mark
  descr := "an attribute of the test library"
  add := fun decl _ _ => logInfo m!"marked {decl}"
}

-- `ref` names no declaration, as Mathlib's `mono` (the module is known only from the import that ran it)
initialize registerBuiltinAttribute {
  name := `lf_reg_label
  ref := `lf_reg_label
  descr := "an attribute of the test library whose ref is no declaration"
  add := fun decl _ _ => logInfo m!"labelled {decl}"
}
"""
BODY = "theorem t : 1 + 1 = 2 := rfl\n#check t\nexample : True := trivial\n"
WITH = [  # files that import Reg: label, text
    ("its linters run", "import Reg\n\n" + BODY),
    ("its option and attribute work",
     "import Reg\n\nset_option linter.lfReg false\n@[lf_reg_mark] theorem t : True := trivial\n"
     "@[lf_reg_label] theorem t2 : True := trivial\n"
     "set_option trace.lfReg true in\nexample : True := trivial\n"),
]
PLAIN = "import Lean\n\n" + BODY


SLOW = ("import Lean\n\nopaque g : Nat → Nat\naxiom g_step (n : Nat) : g n = g (n + 1)\n"
        "set_option maxHeartbeats 0 in\nset_option maxRecDepth 100000 in\ntheorem slow : g 0 = 0 := by\n"
        "  simp (config := { maxSteps := 100000 }) only [g_step]\n")


def body(k, n=8):
    return "".join(f"theorem t{i} : {k} + {i} = {k + i} := by decide\n#check t{i}\n" for i in range(n))
WITHOUT = [  # files that do not import it: label, text, whether the engine must decline
    ("no name of the library", PLAIN, False),
    ("replayed", PLAIN, False),
    ("a longer word that contains the attribute's name", PLAIN + "def lf_reg_marker := 1\n", False),
    ("the attribute", PLAIN + "@[lf_reg_mark] theorem u : True := trivial\n", True),
    ("the option", PLAIN + "set_option linter.lfReg false\n", True),
    ("the option, quoted", PLAIN + "set_option «linter».lfReg false\n", True),
    ("the trace class", PLAIN + "set_option trace.lfReg true in\nexample : True := trivial\n", True),
    ("the attribute's name in a comment", PLAIN + "-- lf_reg_mark\n", True),
    ("the attribute whose ref is no declaration", PLAIN + "@[lf_reg_label] theorem u : True := trivial\n", True),
    ("the attribute's name after a dot (a field)",
     PLAIN + "def Nat.lf_reg_mark (n : Nat) : Nat := n\nexample : (1 : Nat).lf_reg_mark = 1 := rfl\n"
     "example (n : Nat) : n.lf_reg_mark = n := rfl\n", False),
    ("the attribute's name after a dot, and alone", PLAIN + "example : (1 : Nat).succ = 2 := rfl\n-- lf_reg_mark\n", True),
]


class Run:
    def __init__(self, top, lib, tag, env=None):
        self.lib, self.tag, self.failures, self.n = lib, tag, [], 0
        self.work = os.path.join(top, tag)
        os.makedirs(self.work)
        old = {k: os.environ.get(k) for k in (env or {})}
        os.environ.update(env or {})
        self.eng = Engine(os.path.join(top, "store-" + tag))
        for k, v in old.items():
            if v is None: del os.environ[k]
            else: os.environ[k] = v

    def write(self, text):
        """Every file is `t.lean` in a directory of its own: the main module's name is part of a result's key."""
        self.n += 1
        cwd = os.path.join(self.work, str(self.n))
        os.makedirs(cwd)
        open(os.path.join(cwd, "t.lean"), "w").write(text)
        return cwd

    def judge(self, label, cwd, got, decline, want=None):
        """`decline`: False (must equal stock), True (must decline), or a text the decline must contain."""
        st = got.get("stats", {})
        exp = _run_stock("t.lean", cwd, lean_path=self.lib)
        if decline:
            ok = "decline" in got and (decline is True or decline in got["decline"])
        else:
            ok = "decline" not in got and got["code"] == exp["code"] and got["out"] == exp["out"]
        for k, v in (want or {}).items():
            if st.get(k) != v:
                ok = False
        # a pass started over for linters names them, and only then
        if bool(st.get("reruns")) != bool(st.get("lintersRegistered")):
            ok = False
        print(f"{'ok  ' if ok else 'FAIL'} [{self.tag}] {label}: "
              + (f"declined: {got['decline']}" if "decline" in got else
                 f"code {got['code']}, {got['out'].count('warning')} warnings (stock {exp['out'].count('warning')})")
              + f"; replayed={st.get('replayed')}/{st.get('cmds')} foreignInits={st.get('foreignInits')}"
                f" foreignLinters={st.get('foreignLinters')} foreignNames={st.get('foreignNames')}"
                f" reruns={st.get('reruns')} lintersRegistered={st.get('lintersRegistered')}", flush=True)
        if not ok:
            self.failures.append(f"[{self.tag}] {label}")
            print("--- stock\n" + exp["out"] + "--- engine\n" + got.get("out", "") + f"--- want {want}")

    def one(self, label, text, decline, want=None, **extra):
        cwd = self.write(text)
        self.judge(label, cwd, self.eng.check("t.lean", cwd=cwd, leanPath=self.lib, **extra), decline, want)

    def many(self, items, delays=None):
        """Checks at the same time: (label, text, decline, want) each; `delays` are milliseconds before
        each one starts."""
        cwds = [self.write(text) for _, text, _, _ in items]
        delays = delays or [0] * len(items)
        got = self.eng.check_many([("t.lean", cwd, dict(leanPath=self.lib, delayMs=ms))
                                   for cwd, ms in zip(cwds, delays)])
        for (label, _, decline, want), cwd, g in zip(items, cwds, got):
            self.judge(label, cwd, g, decline, want)

    def close(self):
        self.eng.close()
        return self.failures


def main():
    top = tempfile.mkdtemp(prefix="lfforeign-")
    src, lib = os.path.join(top, "src"), os.path.join(top, "lib")
    for d in (src, lib): os.makedirs(d)
    open(os.path.join(src, "Reg.lean"), "w").write(LIB)
    subprocess.run([LEAN, "-o", os.path.join(lib, "Reg.olean"), "Reg.lean"], cwd=src, check=True)
    failures = []
    seen = dict(foreignLinters=3, foreignNames=4)

    r = Run(top, lib, "library first")
    for label, text in WITH:
        r.one("with the library: " + label, text, False, dict(foreignInits=0, foreignLinters=0, foreignNames=0))
    for label, text, decline in WITHOUT:
        want = dict(seen, replayed=4) if label == "replayed" else seen
        r.one("without the library: " + label, text, decline, want)
    r.one("with the library again", WITH[0][1], False, dict(replayed=4))
    failures += r.close()

    r = Run(top, lib, "library second")
    r.one("without the library, before it is loaded", PLAIN, False, dict(foreignInits=0))
    r.one("with the library", WITH[0][1], False)
    r.one("without the library: replayed", PLAIN, False, dict(seen, replayed=4))
    r.one("without the library: edited", PLAIN.replace(":= rfl", ":= by decide"), False, seen)
    r.one("without the library: the attribute", WITHOUT[3][1], True)
    failures += r.close()

    r = Run(top, lib, "at once")
    r.many([("with the library, its first import", "import Reg\n\n" + body(1), False, None),
            ("without the library, during that import", "import Lean\n\n" + body(2), False, None),
            ("without the library, during that import (2)", "import Lean\n\n" + body(3), False, None)])
    for k in range(10, 50, 10):
        r.many([("with the library", "import Reg\n\n" + body(k), False, dict(foreignLinters=0)),
                ("without the library", "import Lean\n\n" + body(k + 1), False, seen),
                ("without the library: the attribute", "import Lean\n\n@[lf_reg_mark] " + body(k + 2), True, None),
                ("with the library, linters off",
                 "import Reg\n\nset_option linter.lfReg false\n" + body(k + 3), False, None),
                ("without the library (2)", "import Lean\n\n" + body(k + 4), False, seen)])
    r.many([("without the library: replayed", "import Lean\n\n" + body(11), False, dict(seen, replayed=17)),
            ("with the library: replayed", "import Reg\n\n" + body(10), False, dict(replayed=17))])
    failures += r.close()

    r = Run(top, lib, "race")
    r.one("without the library", PLAIN, False)
    r.many([("without the library, slow, while the library is first imported", SLOW + body(5), False, None),
            ("with the library, its first import", "import Reg\n\n" + body(6), False, None)], delays=[0, 300])
    r.one("the slow file again", SLOW + body(5), False, seen)
    r.one("the slow file once more: replayed", SLOW + body(5), False, dict(seen, replayed=20))
    failures += r.close()

    # an isolated check never declines: what the library registered is out of its reach
    r = Run(top, lib, "isolated")
    r.one("with the library", WITH[0][1], False, isolated=True)
    for label, text in WITH:
        r.one("with the library: " + label, text, False, isolated=True)
    for label, text, _ in WITHOUT:
        r.one("without the library: " + label, text, False, isolated=True)
    failures += r.close()

    r = Run(top, lib, "strict", env={"LEANFAST_FOREIGN": "strict"})
    r.one("without the library, before it is loaded", PLAIN, False)
    r.one("with the library", WITH[0][1], False)
    r.one("without the library", PLAIN, "initializers of 1 modules")
    failures += r.close()

    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
