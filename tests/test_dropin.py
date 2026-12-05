#!/usr/bin/env python3
"""The drop-in of a release against stock Lean: every command line the client serves gives stock's
standard output and exit code, and every other one exits 64 with its reason.

    test_dropin.py RELEASE_DIR [--toolchain DIR]

Starts a server of the release on a temporary socket and store (as its selftest.sh does), runs each
form through RELEASE_DIR/bin/lean and through stock `lean` (lfharness: LEAN, default the pinned
toolchain), and prints one line per form. Unreadable files must give stock's stderr and exit 1 and no bug bundle.
Exit 0 when all agree.
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lfharness

FILES = {
    "ok.lean": "theorem two_eq : 1 + 1 = 2 := rfl\n\n#eval 6 * 7\n",
    "error.lean": "theorem wrong : 2 + 2 = 5 := rfl\n\n#check Nat.succ\n",
    "sorry.lean": "theorem later (n : Nat) : n + 0 = n := by\n  sorry\n",
    "axioms.lean": "theorem t (p : Prop) : p ∨ ¬p := Classical.em p\n\n#print axioms t\n",
    "with space.lean": "#eval \"space\"\n",
    "empty.lean": "",
    "sub/dir/M.lean": "def m : Nat := 3\n#eval m\nexample : m = 3 := rfl\n",
    "../outside.lean": "#eval (1 : Int) - 5\nexample : False := by decide\n",
}
# (argv after `lean`, working directory relative to the scratch's `w`)
SERVED = [
    (["ok.lean"], "."), (["./ok.lean"], "."), (["error.lean"], "."), (["sorry.lean"], "."),
    (["axioms.lean"], "."), (["with space.lean"], "."), (["empty.lean"], "."),
    (["sub/dir/M.lean"], "."), (["dir/M.lean"], "sub"), (["M.lean"], "sub/dir"), (["../outside.lean"], "."),
    (["@ABS@/w/ok.lean"], "."), (["-j1", "ok.lean"], "."), (["-j", "2", "error.lean"], "."),
    (["sorry.lean", "--threads=4"], "."), (["-j2", "axioms.lean", "-j", "3"], "."),
    (["-M", "2048", "ok.lean"], "."), (["-M2048", "error.lean"], "."), (["sorry.lean", "--memory=8192"], "."),
    (["--memory", "100", "axioms.lean", "-j2"], "."), (["--threads", "2", "ok.lean"], "."),
]
# stock answers these with an error: the same stderr and exit 1 (and no bug bundle)
UNREADABLE = [(["missing.lean"], "."), (["sub/nope.lean"], "."), (["ok.lean/x.lean"], "."), (["sub"], "."),
              (["dir"], "sub"), (["@ABS@/w/missing.lean"], "."),
              # option values that are not numbers: stock's error, exit 1
              (["-M", "x", "ok.lean"], "."), (["--memory", "ok.lean"], "."), (["--memory=", "ok.lean"], "."),
              (["-M12x", "ok.lean"], "."), (["-j", "ok.lean"], "."), (["--threads=x", "ok.lean"], ".")]
REFUSED = [
    ([], "no file"), (["--version"], "the option --version is not supported"),
    (["ok.lean", "-M"], "-M needs a value"), (["ok.lean", "--memory"], "--memory needs a value"),
    (["-o", "x.olean", "ok.lean"], "the option -o is not supported"), (["ok.lean", "error.lean"], "more than one file"),
    (["--json", "ok.lean"], "the option --json is not supported"), (["ok.lean", "-j"], "-j needs a value"),
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("release")
    ap.add_argument("--toolchain", default=os.path.dirname(os.path.dirname(os.path.abspath(lfharness.LEAN))))
    a = ap.parse_args()
    rel = os.path.abspath(a.release)
    stock = os.path.join(a.toolchain, "bin/lean")
    d = tempfile.mkdtemp(prefix="lf-dropin-")
    env = {k: v for k, v in os.environ.items() if not k.startswith("LEAN")}
    env.update(LF_TOOLCHAIN=a.toolchain, LEANFAST_CONFIG=os.path.join(d, "cfg.json"), LEANFAST_BUG_DIR=os.path.join(d, "bugs"))
    json.dump({"socket": f"{d}/s", "store": f"{d}/store", "stock_lean": stock, "toolchain_id": "dropin",
               "deps_fingerprint": "dropin", "engine": "embedded", "concurrency": 2, "thread_budget": 2,
               "warm_headers": 0, "capacity_file": None, "client_wait_s": 120, "niceness": 0},
              open(env["LEANFAST_CONFIG"], "w"))
    for name, text in FILES.items():
        p = os.path.normpath(os.path.join(d, "w", name))
        os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(text)
    log = open(os.path.join(d, "server.log"), "w")
    srv = subprocess.Popen([f"{rel}/bin/leanfastd", "serve"], env=env, stderr=log, stdin=subprocess.DEVNULL)
    bad = 0
    try:
        for _ in range(600):
            if subprocess.run([f"{rel}/bin/leanfastd", "ping"], env=env, capture_output=True).returncode == 0: break
            if srv.poll() is not None: sys.exit(f"the server ended; see {d}/server.log")
            time.sleep(0.1)
        for argv, cwd in SERVED:
            argv = [x.replace("@ABS@", d) for x in argv]
            wd = os.path.join(d, "w", cwd)
            # stock takes the options too: its answer is the reference for the whole command line
            s = subprocess.run([stock, *argv], cwd=wd, capture_output=True, env={k: v for k, v in env.items() if k != "LEANFAST_CONFIG"})
            f = subprocess.run([f"{rel}/bin/lean", *argv], cwd=wd, capture_output=True, env=env)
            same = s.stdout == f.stdout and s.returncode == f.returncode
            bad += not same
            print(f"{'same' if same else 'DIFF'}  lean {' '.join(argv)}  (in w/{cwd}; exit {f.returncode})")
            if not same:
                print(f"    stock exit {s.returncode}, leanfast exit {f.returncode}; stderr {f.stderr.decode()[:300]!r}")
                print("    " + lfharness.first_diff(s.stdout.decode(), f.stdout.decode()).replace("\n", "\n    "))
        for argv, cwd in UNREADABLE:
            argv = [x.replace("@ABS@", d) for x in argv]
            wd = os.path.join(d, "w", cwd)
            s = subprocess.run([stock, *argv], cwd=wd, capture_output=True, env={k: v for k, v in env.items() if k != "LEANFAST_CONFIG"})
            f = subprocess.run([f"{rel}/bin/lean", *argv], cwd=wd, capture_output=True, env=env)
            ok = (s.stdout, s.stderr, s.returncode) == (f.stdout, f.stderr, f.returncode) and s.returncode == 1
            bad += not ok
            print(f"{'same' if ok else 'DIFF'}  lean {' '.join(argv)}  (in w/{cwd}; stock's error, exit {f.returncode})")
            if not ok:
                print(f"    stock {s.returncode} {s.stderr.decode()!r}, leanfast {f.returncode} {f.stderr.decode()!r}")
        filed = os.listdir(os.path.join(d, "bugs")) if os.path.isdir(os.path.join(d, "bugs")) else []
        if filed:
            bad += 1
            print(f"BAD   bug bundles filed for unreadable files: {filed}")
        for argv, why in REFUSED:
            f = subprocess.run([f"{rel}/bin/lean", *argv], cwd=os.path.join(d, "w"), capture_output=True, env=env)
            want = f"leanfast: not served: {why}; only `lean FILE` is served, with at most -j N, -jN, --threads N, --threads=N, -M N, -MN, --memory N or --memory=N\n"
            ok = f.returncode == 64 and f.stderr.decode() == want and not f.stdout
            bad += not ok
            print(f"{'64  ' if ok else 'BAD '}  lean {' '.join(argv)}" + ("" if ok else f"  (exit {f.returncode}: {f.stderr.decode()!r})"))
    finally:
        subprocess.run([f"{rel}/bin/leanfastd", "shutdown"], env=env, capture_output=True)
        try: srv.wait(timeout=30)
        except subprocess.TimeoutExpired: srv.kill()
    if bad:
        print(f"{bad} failed; kept {d}")
        sys.exit(1)
    shutil.rmtree(d)
    print(f"all {len(SERVED) + len(UNREADABLE) + len(REFUSED)} forms as expected")


if __name__ == "__main__":
    main()
