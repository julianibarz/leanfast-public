#!/usr/bin/env python3
"""Mutation recheck: the stale-replay class of leanfast issues #1 and #4, on real submissions.

For every submission in the corpus, a series of versions is checked under the SAME file name, the way
open-math-agents' tools/check.sh and an agent re-checking a scratch file do, and each version's exit
code and output (stdout and stderr together, as check.sh reads them) must equal stock Lean's. The
versions differ only where a server that keyed a command on less than its full input would replay a
stale answer:

  orig        the submission + check.sh's audit tail (`#print axioms T`, or, for every second file, the
              tools/oma_audit.lean block and `#oma_axioms T skipping`)
  thm-sorry   the proof of T (the last theorem) replaced by `by sorry`
  thm-native  the proof of T replaced by `by native_decide`
  dep-sorry   the original T, the proof of an earlier lemma that T's proof names replaced by `sorry`
  orig-again  the original with a comment added (a real proof again after a sorry, new bytes)
  eval-ok / eval-sorry   + an `#eval decide` through a Decidable instance built from a lemma, which
              then becomes `sorry` (stock: exit 1, "Aborting evaluation ...")
  letrec / letrec-gone   + a theorem whose proof has a `let rec` that a later theorem uses, then a proof
              without it (stock: errors, exit 1)
  other-module          thm-sorry again, under a second file name in the same directory

usage: mutation_recheck.py --corpus DIR [--cwd DIR] [--client PATH] [--lean PATH] [--limit N]
                           [--jobs N] [--audit FILE] [--json OUT] [--keep DIR]

  --corpus  directory of submissions (*.lean, read only), e.g. merged proofs/ or the T250 overlay files
  --cwd     directory the checks run in (check.sh: the formal-conjectures checkout, OMA_FC); the
            versions are written there as LfMutation_<n>.lean and removed afterwards. Default: a
            scratch directory (then the corpus may import only what LEAN_PATH reaches).
  --client  the leanfast client (default: `leanfast` on PATH); LEANFAST_CONFIG etc. come from the
            environment
  --lean    stock lean (default: `lean` on PATH). Both run with this process's environment, so run
            the script under `lake env` in the checkout, as check.sh runs `lake env lean`.
  --audit   tools/oma_audit.lean (default: a copy of it in tests/oma_audit.lean)
  --jobs    submissions at a time (each submission's versions run in order: stock, then the client,
            at the same path, so that both see the same file name and main module)

Exit status 0 only when every version of every file is identical to stock (a file whose stock output
differs between two stock runs is reported "unstable" and not counted as a failure).
"""
import argparse, json, os, re, shutil, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
STARTS = re.compile(r"^(theorem|lemma|def|abbrev|instance|example|structure|class|inductive|opaque|axiom|"
                    r"noncomputable|private|protected|@\[|open|namespace|end|section|variable|universe|"
                    r"set_option|attribute|#|/-|--|macro|syntax|elab|notation|infix|prefix|local|scoped|"
                    r"mutual|deriving|initialize|termination_by|decreasing_by)\b|^@\[|^/-|^--|^#")
THM = re.compile(r"^(?:@\[[^\]]*\]\s*)?(?:(?:private|protected|nonrec)\s+)*(theorem|lemma)\s+([^\s:({\[]+)")

EVAL_PROBE = """
def LfMutP (n : Nat) : Prop := n % 2 = 0
theorem LfMutP_iff (n : Nat) : LfMutP n ↔ n % 2 = 0 := {proof}
instance (n : Nat) : Decidable (LfMutP n) := decidable_of_iff _ (LfMutP_iff n).symm
#eval decide (LfMutP 4)
"""
LETREC_ON = """
theorem LfMutA : ∃ n : Nat, n = n :=
  let rec f : Nat → Nat := fun n => n + 1
  ⟨f 0, rfl⟩
theorem LfMutB : LfMutA.f 0 = 1 := by rfl
"""
LETREC_OFF = """
theorem LfMutA : ∃ n : Nat, n = n :=
  ⟨0, rfl⟩
theorem LfMutB : LfMutA.f 0 = 1 := by rfl
"""


def blocks(text):
    """Top-level commands as [start, end) line ranges (a command starts at column 0)."""
    lines = text.splitlines(keepends=True)
    starts = [i for i, l in enumerate(lines) if STARTS.match(l)]
    out = []
    for j, s in enumerate(starts):
        out.append((s, starts[j + 1] if j + 1 < len(starts) else len(lines)))
    return lines, out


def theorems(text):
    """(name, line range, offset of the proof's `:=` within the block text) for each theorem/lemma whose
    body starts with `:=` (not equations)."""
    lines, bs = blocks(text)
    found = []
    for s, e in bs:
        m = THM.match(lines[s])
        if not m:
            continue
        body = "".join(lines[s:e])
        # the first `:=` outside brackets
        depth, k = 0, -1
        for i, c in enumerate(body):
            if c in "([{⟨":
                depth += 1
            elif c in ")]}⟩":
                depth -= 1
            elif c == ":" and body[i:i + 2] == ":=" and depth == 0:
                k = i
                break
        if k >= 0:
            found.append((m.group(2), (s, e), k))
    return lines, found


def replace_proof(text, which, new_body):
    lines, ths = theorems(text)
    name, (s, e), k = which
    body = "".join(lines[s:e])
    trailing = body[len(body.rstrip()):]
    return "".join(lines[:s]) + body[:k] + ":= " + new_body + (trailing or "\n") + "".join(lines[e:])


def tail(thm, oma, audit):
    if oma:
        return "\n" + audit + "\n#oma_axioms " + thm + " skipping\n"
    return "\n#print axioms " + thm + "\n"


def versions(src, idx, audit):
    """[(label, text, second_name)] for one submission, or [] when it has no theorem to mutate."""
    text = src if src.endswith("\n") else src + "\n"
    _, ths = theorems(text)
    if not ths:
        return []
    t = ths[-1]
    # the full name, as check.sh names the theorem: the namespaces open at its line
    ns = []
    for l in text.splitlines()[:t[1][0]]:
        m = re.match(r"^namespace\s+(\S+)", l)
        if m:
            ns.append(m.group(1))
        elif re.match(r"^end\s+(\S+)", l) and ns:
            ns.pop()
    name = ".".join(ns + [t[0]]) if not t[0].startswith("_root_.") else t[0][len("_root_."):]
    oma = idx % 2 == 1
    tl = tail(name, oma, audit)
    lines, _ = theorems(text)
    proof = "".join(lines[t[1][0]:t[1][1]])[t[2]:]
    deps = [x for x in ths[:-1] if re.search(r"(?<![\w.])" + re.escape(x[0].split(".")[-1]) + r"(?![\w])", proof)]
    out = [("orig", text + tl, False),
           ("thm-sorry", replace_proof(text, t, "by sorry") + tl, False),
           ("thm-native", replace_proof(text, t, "by native_decide") + tl, False)]
    if deps:
        out.append(("dep-sorry", replace_proof(text, deps[-1], "sorry") + tl, False))
    out += [("orig-again", text + "-- checked again\n" + tl, False),
            ("eval-ok", text + EVAL_PROBE.format(proof="Iff.rfl") + tl, False),
            ("eval-sorry", text + EVAL_PROBE.format(proof="sorry") + tl, False),
            ("letrec", text + LETREC_ON + tl, False),
            ("letrec-gone", text + LETREC_OFF + tl, False),
            ("other-module", replace_proof(text, t, "by sorry") + tl, True)]
    return out


def run(cmd, path, cwd, timeout):
    t = time.time()
    try:
        p = subprocess.run([cmd, path], cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, timeout=timeout)
        return {"out": p.stdout.decode("utf-8", "replace"), "code": p.returncode, "secs": time.time() - t}
    except subprocess.TimeoutExpired:
        return {"out": "", "code": "timeout", "secs": time.time() - t}


def first_diff(a, b):
    al, bl = a.splitlines(), b.splitlines()
    for i in range(max(len(al), len(bl))):
        x = al[i] if i < len(al) else "<end>"
        y = bl[i] if i < len(bl) else "<end>"
        if x != y:
            return f"line {i + 1}:\n  - {x[:300]}\n  + {y[:300]}"
    return "(same lines; trailing bytes differ)"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--corpus", required=True)
    ap.add_argument("--cwd")
    ap.add_argument("--client", default=shutil.which("leanfast") or "leanfast")
    ap.add_argument("--lean", default=shutil.which("lean") or "lean")
    ap.add_argument("--audit", default=os.path.join(HERE, "oma_audit.lean"))
    ap.add_argument("--limit", type=int, default=30)
    ap.add_argument("--jobs", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=1800)
    ap.add_argument("--json")
    a = ap.parse_args()
    audit = open(a.audit, encoding="utf-8").read()
    own_cwd = a.cwd is None
    cwd = a.cwd or tempfile.mkdtemp(prefix="lfmut-")
    files = sorted(f for f in os.listdir(a.corpus) if f.endswith(".lean"))
    plan = []
    for f in files:
        vs = versions(open(os.path.join(a.corpus, f), encoding="utf-8").read(), len(plan), audit)
        if vs:
            plan.append((f, vs))
        if len(plan) >= a.limit:
            break
    print(f"{len(plan)} submissions, {sum(len(v) for _, v in plan)} versions; checks run in {cwd}", flush=True)
    jout = open(a.json, "a") if a.json else None
    counts = {}
    bad = 0

    def one(n, f, vs):
        """The versions of one submission in order, each: stock, then the client, at the same path."""
        lines = []
        names = (f"LfMutation_{n}.lean", f"LfMutation_{n}_b.lean")
        try:
            for label, text, second in vs:
                nm = names[1] if second else names[0]
                open(os.path.join(cwd, nm), "w", encoding="utf-8").write(text)
                exp = run(a.lean, nm, cwd, a.timeout)
                got = run(a.client, nm, cwd, a.timeout)
                outcome = "same" if (got["out"], got["code"]) == (exp["out"], exp["code"]) else "diff"
                detail = ""
                if outcome == "diff":
                    again = run(a.lean, nm, cwd, a.timeout)
                    if (again["out"], again["code"]) != (exp["out"], exp["code"]):
                        outcome = "same" if (again["out"], again["code"]) == (got["out"], got["code"]) else "unstable"
                    else:
                        detail = first_diff(exp["out"], got["out"])
                lines.append((outcome, f, label, nm, exp, got, detail))
        finally:
            for nm in names:
                try:
                    os.remove(os.path.join(cwd, nm))
                except OSError:
                    pass
        return lines

    try:
        with ThreadPoolExecutor(max(1, a.jobs)) as pool:
            futs = [pool.submit(one, n, f, vs) for n, (f, vs) in enumerate(plan)]
            for fut in futs:
                for outcome, f, label, nm, exp, got, detail in fut.result():
                    counts[outcome] = counts.get(outcome, 0) + 1
                    print(f"{outcome:8} {f} [{label}] as {nm}: stock {exp['code']} ({exp['secs']:.1f} s), "
                          f"leanfast {got['code']} ({got['secs']:.2f} s)", flush=True)
                    if outcome == "diff":
                        bad += 1
                        print(detail, flush=True)
                    if jout:
                        jout.write(json.dumps({"file": f, "label": label, "name": nm, "outcome": outcome,
                                               "stock_code": exp["code"], "code": got["code"],
                                               "stock_secs": exp["secs"], "secs": got["secs"]}) + "\n")
    finally:
        if own_cwd:
            shutil.rmtree(cwd, ignore_errors=True)
    total = sum(counts.values())
    print(f"{counts.get('same', 0)}/{total} identical to stock; " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
    sys.exit(1 if bad or total == 0 else 0)


main()
