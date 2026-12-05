#!/usr/bin/env python3
"""`IO.Process.exit` in a checked file ends that check only, with stock's output and exit code.

`lean` is one process per file: an exit anywhere (`#eval`, a tactic, a proof elaborated in a task, an
`initialize` of an imported module) ends it. The engine is one process for many checks; it turns the exit
into the answer of the check that called it. Checked here, each against stock, in one engine process:

* an `initialize` that exits, and one that throws, in an imported module: every check that imports it gets
  stock's answer, not only the first one (an initializer runs once per process), normal and isolated;
* exits from `#eval`, from a tactic in a theorem's proof (a task of Lean's pool) and `forceExit`, at the
  same time as a slow check that does not exit: the slow check's answer is stock's, and so is each exit's;
* the engine answers a check after all of that.

The file-level cases (what is printed before the exit, exit codes) are in scen/process_exit.txt.
"""
import os, subprocess, sys, tempfile
from lfharness import LEAN, Engine, _run_stock

LIBS = {
    "Bye": "initialize IO.Process.exit 6\ndef x := 1\n",
    "Boom": 'initialize (throw (IO.userError "boom") : IO Unit)\ndef y := 1\n',
    "Fine": "def z := 1\n",
}
SLOW = ("theorem t0 : 2 ^ 12 = 4096 := by decide\n#check t0\n#eval IO.sleep 1500\n#eval IO.println \"slow done\"\n"
        "example : 3 + 4 = 7 := rfl\n")
EVAL_EXIT = '#check Nat\n#eval IO.sleep 300\n#eval (do IO.println "in"; IO.Process.exit 3 : IO Unit)\n#check Nat\n'
TACTIC_EXIT = ("import Lean\nopen Lean Elab Tactic\nelab \"bye\" : tactic => (IO.Process.exit 5 : IO Unit)\n"
               "#eval IO.sleep 300\ntheorem u : True := by\n  bye\n  trivial\n#check u\n")
FORCE_EXIT = "#check Nat\n#eval IO.sleep 300\n#eval (IO.Process.forceExit 9 : IO Unit)\n"


class Run:
    def __init__(self, top, lib):
        self.top, self.lib, self.failures, self.n = top, lib, [], 0
        self.eng = Engine(os.path.join(top, "store"))

    def write(self, text):
        self.n += 1
        cwd = os.path.join(self.top, "w", str(self.n))
        os.makedirs(cwd)
        open(os.path.join(cwd, "t.lean"), "w").write(text)
        return cwd

    def judge(self, label, cwd, got):
        exp = _run_stock("t.lean", cwd, lean_path=self.lib)
        ok = ("decline" not in got and "internal" not in got and got["code"] == exp["code"]
              and got["out"] == exp["out"])
        print(f"{'ok  ' if ok else 'FAIL'} {label}: code {got.get('code')} (stock {exp['code']}), "
              f"{len(got.get('out', ''))} bytes (stock {len(exp['out'])})", flush=True)
        if not ok:
            self.failures.append(label)
            print("--- stock\n" + exp["out"] + "--- engine\n" + got.get("out", "") + f"--- {got}")

    def one(self, label, text, **extra):
        cwd = self.write(text)
        self.judge(label, cwd, self.eng.check("t.lean", cwd=cwd, leanPath=self.lib, **extra))

    def many(self, items, **extra):
        cwds = [self.write(text) for _, text in items]
        got = self.eng.check_many([("t.lean", cwd, dict(leanPath=self.lib, **extra)) for cwd in cwds])
        for (label, _), cwd, g in zip(items, cwds, got):
            self.judge(label, cwd, g)


def main():
    top = tempfile.mkdtemp(prefix="lfexit-")
    src, lib = os.path.join(top, "src"), os.path.join(top, "lib")
    for d in (src, lib): os.makedirs(d)
    for name, text in LIBS.items():
        open(os.path.join(src, name + ".lean"), "w").write(text)
        subprocess.run([LEAN, "-o", os.path.join(lib, name + ".olean"), name + ".lean"], cwd=src, check=True)
    r = Run(top, lib)
    for rnd in range(2):
        for iso in (False, True):
            tag = f"round {rnd + 1}{', isolated' if iso else ''}"
            r.one(f"[{tag}] an imported initializer exits", "import Bye\n#eval IO.println \"main\"\n", isolated=iso)
            r.one(f"[{tag}] an imported initializer throws", "import Boom\n#eval IO.println \"main\"\n",
                  isolated=iso)
            r.one(f"[{tag}] it is imported beside another module", "import Fine\nimport Bye\n#check z\n",
                  isolated=iso)
            r.one(f"[{tag}] a module without it", "import Fine\n#check z\n", isolated=iso)
    for iso in (False, True):
        tag = "at once, isolated" if iso else "at once"
        r.many([(f"[{tag}] slow, no exit", SLOW), (f"[{tag}] #eval exits", EVAL_EXIT),
                (f"[{tag}] a tactic in a proof exits", TACTIC_EXIT), (f"[{tag}] forceExit", FORCE_EXIT),
                (f"[{tag}] slow, no exit (2)", SLOW.replace("t0", "t1"))], isolated=iso)
    r.one("afterwards: a plain check", "theorem w : 1 + 1 = 2 := rfl\n#check w\n")
    r.eng.close()
    print(f"{len(r.failures)} failures" + (": " + "; ".join(r.failures) if r.failures else ""))
    return 1 if r.failures else 0


if __name__ == "__main__":
    sys.exit(main())
