# Mutation recheck (switch gate)

`tests/mutation_recheck.py` checks real submissions with leanfast and with stock Lean, version after
version under the same file name, and fails on any difference in exit code or output. The versions change
only what a stale replay would miss: the proof of the audited theorem (`sorry`, `native_decide`), the proof
of a lemma it uses, an `#eval` through a `Decidable` instance built from a lemma that becomes `sorry`, a
`let rec` that a later theorem uses, and the same text under a second module name. Every version ends with
check.sh's audit: `#print axioms T`, or for every second file `tools/oma_audit.lean` (copied in
`tests/oma_audit.lean`) and `#oma_axioms T skipping`. The script's docstring lists the versions.

## On a VM with the open-math-agents setup

1. A leanfast server running with the configuration under test, and its client (`leanfast`) built.
   `LEANFAST_CONFIG` must name that configuration in the environment of the script.
2. The formal-conjectures checkout that check.sh uses (`OMA_FC`), with the merged reductions and statements
   prepared and built (run `tools/check.sh` once on any submission, or `lake build OMAStatements
   OMAReductions` there), so that the corpus's imports resolve.
3. A corpus directory of `.lean` submissions: for example the T250 overlay files, or `proofs/` of
   open-math-agents. It is only read.

```
cd "$OMA_FC"
lake env python3 /path/to/leanfast/tests/mutation_recheck.py \
    --corpus /path/to/corpus --cwd "$OMA_FC" \
    --client /path/to/leanfast/bin/leanfast \
    --lean "$(lake env which lean)" \
    --limit 30 --jobs 4 --json /tmp/mutation.jsonl
```

`lake env` gives both commands the LEAN_PATH that check.sh's `lake env lean` gets. The versions are written
to `$OMA_FC/LfMutation_<n>.lean` (and `_b`) and removed afterwards. For each version, stock runs first,
then the client, at the same path. The exit status is 0 only when every version is identical to stock. A
version whose stock output differs between two stock runs is reported `unstable` and does not fail the
run. A stock run with Mathlib takes 10 to 60 s, so 30 files with 10 versions each take one to three hours
at `--jobs 4`.

Without `--cwd`, the checks run in a scratch directory. That is enough for a corpus that imports only what
`LEAN_PATH` reaches.

## Gate

Pass: the last line reads `N/N identical to stock`. Any `diff` line is a stale replay or another
divergence. The lines before it show the first differing line of stock (`-`) and leanfast (`+`).
