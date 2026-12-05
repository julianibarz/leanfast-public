#!/usr/bin/env python3
"""The tactic memo (LEANFAST_TACTIC_MEMO=1): versions of a file checked in turn, each equal to stock.

  python3 tests/test_tactic_memo.py

Each case is a list of versions of one file, checked in order at one path by one engine with the memo on
(and the tactic log, to count answers). Every version must equal stock byte for byte. Cases:
- edit: a proof in the shape of an agent's iteration (`grind`, `omega`, `simp`); the second version
  changes two tactics, the others are answered from the memo (at least 5 answers).
- counters: an error message that shows metavariable numbers (`?m.N`, `?u.N`) after tactics answered from
  the memo: the numbers are stock's only if the answer moves the counters as the run did.
- simpset: the simp lemma a stored `simp` used loses `@[simp]` in an earlier command: stock's `simp` fails,
  and the memo must not answer (the key holds what identifies the state before the command).
- hints: closing runs that elaborate terms of their syntax first (simp arguments, a `grind` term), answered
  after an edit of an earlier theorem's proof (the statement unchanged) and a `skip` added before them:
  the terms are elaborated again, so the info trees the linters read are stock's. `hint2` is the case of
  a hypothesis whose only use is a simp argument under `linter.unusedVariables.analyzeTactics` (stock
  prints no unused-variable warning, only the unused-simp-argument one); `hint1` warns about both.
- vieta: the shape of the vieta proof with hinted closers (`grind [congrArg ..]`, `simp [hsum]`, and a
  `simpa .. using`, which is not answered: it moves the info trees under a node with the simplified goal);
  the second version changes the last step.
- vieta10: the shape of vieta_step #4 -> #5, ten hinted closers in one proof with the hint lists of
  two changed: exactly the eight unchanged ones are answered, and the final `exact h10`.
- insert: seven plain theorems and definitions inserted above an unchanged proof (Basic #4): all ten of
  its closers and the final `exact` are answered (the key's chain leaves plain declarations out,
  `Engine.memoNeutralDecl`).
- insert_simp, insert_inst: then a `@[simp]` lemma or an instance inserted as well: nothing is answered.
- shadow: a constant inserted in the namespace that shadows the name a hint uses: not answered (a plain
  theorem inserted instead, in the version before, leaves the answer).
- depchange: a plain definition that the goal names changes value (stock's `simp +decide` then fails): not
  answered (the key holds the constants the goal names, through their values); the control as in shadow.
- keep: `exact` closers, whose terms a plan cannot elaborate again the same way: their info trees are kept
  and put back (`Entry.trees`), so `linter.unusedVariables` sees the hypothesis used only inside them and
  warns about the unused one and the unused `have` as stock does; then the same with the closer moved.
- replay: a proof changed and changed back twice: the fourth check replays every command.
- kernel: `rfl` on a definition whose value changed below a definition the proof names: the changed
  command changes the state the key holds, so the memo does not answer (before the key held it, it
  answered, the kernel rejected the proof and the check ran again without the memo).
"""
import json, os, shutil, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

work = tempfile.mkdtemp(prefix="lftm-")
import atexit, shutil as _sh
atexit.register(_sh.rmtree, work, True)
LOG = os.path.join(work, "tactics.jsonl")
os.environ["LEANFAST_TACTIC_MEMO"] = "1"
os.environ["LEANFAST_TACTIC_LOG"] = LOG
# store every closing run, however short (`decide` here takes well under 1 ms)
os.environ["LEANFAST_TACTIC_LOG_MS"] = "0"
os.environ["LEANFAST_TACTIC_MEMO_MIN_MS"] = "0"
from lfharness import Engine, _run_stock  # noqa: E402

EDIT4 = """theorem mimic (x y z : Int) (a b c d e : Nat) (h1 : a + 2*b ≤ 3*c + d) (h2 : 2*c + e ≤ a + 7)
    (h3 : b + c + d ≤ 4*e + 1) (h4 : 3*a + b ≤ 2*d + e + 5) (hxy : x = y + 1) :
    (x+y)^6 = (2*y+1)^6 ∧ a + b + c ≤ 4*e + 2*d + 13 ∧ (y+z)^5 - z^5 = y^5 + 5*y^4*z + 10*y^3*z^2 + 10*y^2*z^3 + 5*y*z^4 := by
  have e1 : (x+y+z)^7 = (x+y+z)^3 * (x+y+z)^4 := by grind
  have l1 : a + b ≤ 3*c + d := by omega
  have l2 : 2*c ≤ a + 7 := by omega
  have l3 : a + b + c ≤ 4*e + 2*d + 13 := by omega
  have e2 : (y+z)^5 = y^5 + 5*y^4*z + 10*y^3*z^2 + 10*y^2*z^3 + 5*y*z^4 + z^5 := by grind
  have e4 : (x-z)^6*(x+z)^6 = (x^2-z^2)^6 := by grind
  have e5 : (x*y-z)^5 = (z-x*y)^5 * (-1) := by grind
  have e3 : x + y = 2*y + 1 := by simp [hxy]; omega
  refine ⟨?_, l3, ?_⟩
  · rw [e3]
  · simp [e2]
"""
EDIT5 = EDIT4.replace("by simp [hxy]; omega", "by rw [hxy]; omega").replace("  · simp [e2]", "  · rw [e2]; omega")

CNT1 = """theorem u (a b : Nat) (h : a < b) (hx : b < 10) : a + 1 ≤ b := by
  have q : a ≤ b := by omega
  have w := id
  exact w
"""
CNT2 = CNT1.replace("by omega\n", "by omega\n  have q2 : 0 ≤ a := by omega\n")
CNT3 = CNT2.replace("exact w", "exact (w)")

K1 = "def f : Nat := 1\ndef g : Nat := f + 0\ntheorem t : g = 1 := by rfl\n"
K2 = K1.replace(":= 1\n", ":= 2\n", 1)

S1 = "def foo (x : Nat) : Nat := x\n@[simp] theorem foo_eq (x : Nat) : foo x = x := rfl\nexample : foo 3 = 3 := by simp\n"
S2 = S1.replace("@[simp] theorem", "theorem")

HINT1 = """theorem pad (x : Nat) : x + 0 = x := by simp
theorem hint1 (a b : Nat) (hb : b = 1) (k : a ≤ 5) : a + 0 ≤ a + 1 := by simp [hb]
set_option linter.unusedVariables.analyzeTactics true in
theorem hint2 (a b : Nat) (k : a ≤ 5) : a ≤ a + 1 := by
  have hb : b = b := rfl
  simp [hb]
set_option linter.unusedVariables.analyzeTactics true in
theorem hint3 (a b : Nat) (k : a ≤ 5) : a ≤ a + 2 := by
  have hb : b + 0 = b := rfl
  grind [congrArg (· + 0) hb]
"""
# the earlier theorem's proof changes (its statement does not) and each later proof gains a `skip`
HINT2 = HINT1.replace("x + 0 = x := by simp", "x + 0 = x := by omega").replace(
    ":= by simp [hb]", ":= by\n  skip\n  simp [hb]").replace("rfl\n  simp", "rfl\n  skip\n  simp").replace(
    "rfl\n  grind", "rfl\n  skip\n  grind")

VIETA1 = """theorem vieta_hints {n a c : Nat} (ha : 1 < a) (han : a < n) (hsum : c*a = n+1) :
    n*(c*a) = n*(n+1) ∧ c*a*a = (n+1)*a ∧ n < c*a := by
  have h1 : n*(c*a) = n*(n+1) := by grind [congrArg (n * ·) hsum]
  have h2 : c*a*a = (n+1)*a := by simpa [Nat.mul_comm] using congrArg (· * a) hsum
  have h3 : n < c*a := by simp [hsum]
  exact ⟨h1, h2, h3⟩
"""
VIETA2 = VIETA1.replace("exact ⟨h1, h2, h3⟩", "refine ⟨h1, h2, ?_⟩\n  exact h3")

# the shape of vieta_step #4 -> #5: ten hinted closers in one proof, the hint lists of two changed
V10_HINTS = ["congrArg (n * ·) hsum", "congrArg (· * a) hsum", "congrArg (fun x => x * x) hsum",
             "congrArg (· + n) hsum", "congrArg (c * ·) hsum", "congrArg (· * c) hsum",
             "congrArg (fun x => x * a * a) hsum", "congrArg (· + a) hsum", "congrArg (2 * ·) hsum",
             "congrArg (fun x => x * (n + 1)) hsum"]
V10_GOALS = ["n*(c*a) = n*(n+1)", "c*a*a = (n+1)*a", "c*a*(c*a) = (n+1)*(n+1)", "c*a+n = n+1+n",
             "c*(c*a) = c*(n+1)", "c*a*c = (n+1)*c", "c*a*a*a = (n+1)*a*a", "c*a+a = n+1+a",
             "2*(c*a) = 2*(n+1)", "c*a*(n+1) = (n+1)*(n+1)"]


def vieta10(hints):
    return ("theorem vieta_step (n a c : Nat) (hsum : c*a = n+1) (ha : 1 < a) (han : a < n) :\n"
            "    c*a*(n+1) = (n+1)*(n+1) := by\n"
            + "".join(f"  have h{i} : {g} := by grind [{h}]\n" for i, (g, h) in enumerate(zip(V10_GOALS, hints), 1))
            + "  exact h10\n")


V10A = vieta10(V10_HINTS)
V10B = vieta10([h.replace("(· + n)", "(fun x => x + n)").replace("(· + a)", "(fun x => x + a)") for h in V10_HINTS])

# seven plain declarations inserted above unchanged proofs (Basic #4): the proofs are answered
INSERTED = """theorem ins_zero (n : Nat) : n + 0 = n := rfl
def track (n : Nat) : Nat := n + 1
theorem track_zero : track 0 = 1 := rfl
theorem ins_comm (a b : Nat) : a + b = b + a := Nat.add_comm a b
def track2 : Nat → Nat
  | 0 => 0
  | n + 1 => track2 n + 2
theorem track2_one : track2 1 = 2 := rfl
theorem classification (n : Nat) (h : n < 2) : n = 0 ∨ n = 1 := by omega

"""
# what a tactic can find without a name: a simp lemma, an instance
INS_SIMP = "@[simp] theorem ins_simp (n : Nat) : n * 1 = n := Nat.mul_one n\n\n"
INS_INST = "instance insInst : Inhabited (Fin 3) := ⟨0⟩\n\n"
# a constant that shadows the name a hint uses
SHADOW1 = """namespace Foo
theorem t (a b : Nat) (h : a ≤ b) : a ≤ b + 1 := by simp [Nat.le_succ_of_le h]
end Foo
"""
SHADOW2 = SHADOW1.replace("namespace Foo\n", "namespace Foo\ntheorem Nat.le_succ_of_le {n m : Nat} (h : n ≤ m) : "
                          "n ≤ m + 1 := _root_.Nat.le_succ_of_le h\n")
# a plain definition the goal names changes value
DEP1 = "def lim : Nat := 10\n\ntheorem w : lim < 11 := by simp +decide\n"
DEP2 = DEP1.replace(":= 10", ":= 12")
# the controls: a plain theorem inserted instead, which leaves the answers
SHADOW_CTL = SHADOW1.replace("namespace Foo\n", "namespace Foo\ntheorem other_lemma (a : Nat) : a ≤ a + 2 := by omega\n")
DEP_CTL = DEP1.replace("\ntheorem w", "\ntheorem other_lemma (a : Nat) : a ≤ a + 2 := by omega\n\ntheorem w")

# a proof changed back and forth: every command of the fourth check is replayed. (The memo's writer of
# segments once drew random numbers, and the engine keeps no result of a command that saw the generator
# move; that race needs a large segment written while the next check starts, which this case does not
# reliably make.)
REP1 = """theorem ra (x y : Nat) (h : x ≤ y) : x ≤ y + 2 := by
  have a : x ≤ y + 1 := by omega
  omega

theorem rb (x y : Nat) (h : x + 1 ≤ y) : x ≤ y := by omega
"""
REP2 = REP1.replace("x ≤ y + 1 := by omega", "x ≤ y + 3 := by omega")

# closers whose terms are elaborated against the goal (`exact`): their info trees are kept with the entry and
# put back on an answer; `h` is used only inside them, `h2` and the `have` are unused (stock warns about both)
KEEP1 = """theorem k (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a ≤ b + 1 := by
  have hu : c ≤ c := Nat.le_refl c
  exact Nat.le_succ_of_le h

theorem k2 (a b : Nat) (h : a ≤ b) : a ≤ b + 1 ∧ a ≤ b + 2 := by
  refine ⟨Nat.le_succ_of_le h, ?_⟩
  exact Nat.le_trans (Nat.le_succ_of_le h) (Nat.le_succ _)
"""
KEEP2 = "theorem other_lemma (a : Nat) : a ≤ a + 2 := by omega\n\n" + KEEP1
# the same with the closers moved to other lines and columns
KEEP3 = KEEP2.replace("  exact Nat.le_succ_of_le h", "  skip\n  exact Nat.le_succ_of_le h")

CASES = {
    "edit": [EDIT4, EDIT5],
    "counters": [CNT1, CNT2, CNT3],
    "kernel": [K1, K2],
    "simpset": [S1, S2],
    "hints": [HINT1, HINT2],
    "vieta": [VIETA1, VIETA2],
    "vieta10": [V10A, V10B],
    "insert": [V10A, INSERTED + V10A],
    "insert_simp": [V10A, INSERTED + V10A, INS_SIMP + INSERTED + V10A],
    "insert_inst": [V10A, INSERTED + V10A, INS_INST + INSERTED + V10A],
    "shadow": [SHADOW1, SHADOW_CTL, SHADOW2],
    "depchange": [DEP1, DEP_CTL, DEP2],
    "replay": [REP1, REP2, REP1, REP2],
    "keep": [KEEP1, KEEP2, KEEP3],
}


def hits():
    if not os.path.exists(LOG):
        return []
    return [j for j in map(json.loads, open(LOG)) if j.get("memo") == "hit"]


def main():
    fails = 0
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-", dir=work))
    try:
        for name, versions in CASES.items():
            d = os.path.join(work, name)
            os.makedirs(d)
            # stock first, so that the engine's checks of a case follow each other at once
            exps = []
            for text in versions:
                open(os.path.join(d, f"{name}.lean"), "w").write(text)
                exps.append(_run_stock(f"{name}.lean", d))
            for i, text in enumerate(versions, 1):
                open(os.path.join(d, f"{name}.lean"), "w").write(text)
                exp = exps[i - 1]
                before = len(hits())
                r = eng.check(f"{name}.lean", d)
                st = r.get("stats") or {}
                n = len(hits()) - before
                same = r.get("out") == exp["out"] and r.get("code") == exp["code"]
                want = {"edit": {2: lambda: n >= 5}, "kernel": {2: lambda: n == 0},
                        "counters": {3: lambda: n >= 2}, "hints": {2: lambda: n >= 3},
                        "vieta": {2: lambda: n >= 2}, "vieta10": {2: lambda: n == 9},
                        "insert": {2: lambda: n == 11},
                        "insert_simp": {2: lambda: n == 11, 3: lambda: n == 0},
                        "insert_inst": {2: lambda: n == 11, 3: lambda: n == 0},
                        "shadow": {2: lambda: n == 1, 3: lambda: n == 0},
                        "depchange": {2: lambda: n == 1, 3: lambda: n == 0},
                        "replay": {4: lambda: st.get("elaborated") == 0},
                        "keep": {2: lambda: n == 2, 3: lambda: n >= 1}}.get(name, {})
                extra = want[i]() if i in want else True
                ok = same and extra
                fails += not ok
                print(f"{'ok  ' if ok else 'FAIL'} {name} v{i}: same={same} answers={n} reruns={st.get('reruns')} "
                      f"total={st.get('totalMs')} ms (stock {exp['secs']*1000:.0f} ms)", flush=True)
                if not same:
                    print("  stock :", exp["out"][:1200])
                    print("  engine:", (r.get("out") or "")[:1200])
    finally:
        eng.close()
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
