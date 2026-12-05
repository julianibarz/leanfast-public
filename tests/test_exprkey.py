#!/usr/bin/env python3
"""`DeclCache.exprKey` through the engine (`LEANFAST_TEST_EXPRKEY=1`, with `LEANFAST_DECL_CACHE=1`).

  LF_ENGINE=lean/build/lfengine LEANFAST_SYSROOT=... python3 tests/test_exprkey.py

The hook prints `exprKey <hex>` or `exprKey none` for each definition named `exprKeyProbe`; the probe's value
is the same closed term `foo + 1` (or a constructor) in every file.
1. a constant the term uses defined differently in the file: different keys;
2. the same definitions with other declarations around them: the same key;
3. a term naming a constant the kernel treats by name (`Nat`, under `prelude`) defined in the file: none;
   a constant of a `prelude` file that is not one of those: a key.
"""
import json, os, re, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ENGINE = os.environ.get("LF_ENGINE", os.path.join(HERE, "../lean/build/lfengine"))
FILES = {
    "a": "def foo : Nat := 3\ndef exprKeyProbe : Nat := foo + 1\n",
    "b": "def foo : Nat := 4\ndef exprKeyProbe : Nat := foo + 1\n",
    "c": "def other : Nat := 7\ntheorem t : other = 7 := rfl\ndef foo : Nat := 3\ndef bar := 2\n"
         "def exprKeyProbe : Nat := foo + 1\n",
    "d": "prelude\ninductive Nat where\n  | zero\n  | succ (n : Nat)\ndef exprKeyProbe : Nat := Nat.zero\n",
    "e": "prelude\ninductive Foo where\n  | zero\ndef exprKeyProbe : Foo := Foo.zero\n",
}
failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


def main():
    d = tempfile.mkdtemp(prefix="lfexprkey-")
    paths = {}
    for k, src in FILES.items():
        paths[k] = os.path.join(d, k + ".lean")
        open(paths[k], "w").write(src)
    req = "".join(json.dumps({"file": paths[k]}) + "\n" for k in FILES)
    env = dict(os.environ, LEANFAST_TEST_EXPRKEY="1", LEANFAST_DECL_CACHE="1")
    p = subprocess.run([ENGINE, "serve", "-"], input=req.encode(), capture_output=True, env=env, timeout=900)
    text = p.stdout.decode() + p.stderr.decode()
    found = re.findall(r"exprKey ([0-9a-f]{64}|none)", text)
    ok(len(found) == len(FILES), f"one probe line per file ({len(found)})")
    if len(found) != len(FILES):
        print(text[-2000:])
        sys.exit(1)
    key = dict(zip(FILES, found))
    ok(key["a"] != "none" and key["b"] != "none" and key["a"] != key["b"], "foo := 3 vs foo := 4: different keys")
    ok(key["a"] == key["c"], "same foo, other declarations around it: same key")
    ok(key["d"] == "none", "Nat defined in the file: none")
    ok(key["e"] != "none", "a prelude file's own inductive: a key")
    print("all ok" if not failures else f"{len(failures)} failed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
