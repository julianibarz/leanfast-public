#!/usr/bin/env python3
"""Inputs that are in no command's text (GitHub issues #1 case 4, #2, #4), through the real server and client.

Starts `leanfastd serve` with a private configuration (socket, spool and store in a scratch directory) and
runs the client the way `lean FILE` is run, then compares stdout+stderr and the exit code with stock Lean:

  xfile    the same file text with a different proof, under file names outside the working directory, under
           one name in two directories, and under one check.sh-style name (OMASubmission_<pid>.lean) used
           again by another submission; the appended audit is tests/oma_audit.lean's `#oma_axioms`
  state    `initialize r : IO.Ref Nat` in an imported module bumped by a command: every check starts from
           the initial value, also after a restart with the same store
  static   a module under a static root rebuilt at the same size; checked after the roots' recheck time
  mtime    a module under a mutable root rebuilt with its size and mtime kept (`touch -r`)
  incl     `include_str` of a file that changes, for the same bytes and for new bytes

usage: test_stale_inputs.py [CASE...]      LF_BIN: directory with leanfastd and leanfast
                                            (default ~/lefttosolve/leanfast/bin); LEAN: stock lean
"""
import json, os, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
BIN = os.environ.get("LF_BIN", os.path.expanduser("~/lefttosolve/leanfast/bin"))
LEAN = os.environ.get("LEAN", "/home/claude/tc/lean-4.33.1-linux/bin/lean")
CFG = os.path.join(HERE, "../linux/leanfast.linux.json")
# the engine looks at a static root's files again after this long
STATIC_RECHECK_S = 3.5


def strip_comments(text):
    return "\n".join(l for l in text.splitlines() if not l.strip().startswith("//"))


class Server:
    def __init__(self, top):
        self.top = top
        cfg = json.loads(strip_comments(open(CFG).read()))
        cfg.update(socket=f"{top}/run/s.sock", spool=f"{top}/run/spool", store=f"{top}/store", warm_headers=0,
                   stock_lean=LEAN, concurrency=2, thread_budget=4, memory_soft_gb=10, memory_hard_gb=12,
                   memory_abort_gb=13, memory_idle_restart_gb=0, bug_dir=None)
        os.makedirs(f"{top}/run", exist_ok=True)
        self.cfg = f"{top}/cfg.json"
        json.dump(cfg, open(self.cfg, "w"))
        self.start()

    def ctl(self, *cmd):
        return subprocess.run([f"{BIN}/leanfastd", *cmd, "--config", self.cfg], capture_output=True, timeout=60)

    def start(self):
        env = dict(PATH="/usr/bin:/bin", HOME=os.environ.get("HOME", "/"), TMPDIR=os.environ.get("TMPDIR", "/tmp"))
        self.p = subprocess.Popen([f"{BIN}/leanfastd", "serve", "--config", self.cfg], stdin=subprocess.DEVNULL,
                                  stdout=open(f"{self.top}/server.out", "ab"), stderr=open(f"{self.top}/server.err", "ab"),
                                  env=env)
        t0 = time.time()
        while self.ctl("status").returncode:
            if self.p.poll() is not None or time.time() - t0 > 60:
                sys.exit("the server did not start: " + open(f"{self.top}/server.err").read()[-2000:])
            time.sleep(0.2)

    def stop(self):
        self.ctl("shutdown")
        try:
            self.p.wait(30)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait()

    def lean(self, path, cwd, lean_path=None):
        env = dict(PATH="/usr/bin:/bin", HOME=os.environ.get("HOME", "/"), LEANFAST_CONFIG=self.cfg)
        if lean_path:
            env["LEAN_PATH"] = lean_path
        p = subprocess.run([f"{BIN}/leanfast", path], cwd=cwd, env=env, capture_output=True, timeout=600)
        return p.stdout.decode(errors="replace") + p.stderr.decode(errors="replace"), p.returncode


def stock(path, cwd, lean_path=None):
    env = dict(os.environ)
    env.pop("LEAN_PATH", None)
    if lean_path:
        env["LEAN_PATH"] = lean_path
    p = subprocess.run([LEAN, path], cwd=cwd, env=env, capture_output=True, timeout=600)
    return p.stdout.decode(errors="replace") + p.stderr.decode(errors="replace"), p.returncode


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


def main():
    cases = sys.argv[1:] or ["xfile", "state", "mtime", "incl", "static"]
    top = tempfile.mkdtemp(prefix="lfstale-")
    srv = Server(top)
    failures = []

    def compare(label, path, cwd, lean_path=None):
        exp = stock(path, cwd, lean_path)
        got = srv.lean(path, cwd, lean_path)
        ok = exp == got
        print(f"{'ok  ' if ok else 'FAIL'} {label}: stock {exp[1]}, leanfast {got[1]}", flush=True)
        if not ok:
            print(f"   stock:    {exp[0][-500:]!r}\n   leanfast: {got[0][-500:]!r}")
            failures.append(label)

    try:
        if "xfile" in cases:
            audit = open(os.path.join(HERE, "oma_audit.lean")).read()
            src = lambda proof: (f"import Lean\n\ndef ans : Nat := 3\n\ntheorem main : ans = 3 := {proof}\n\n"
                                 f"{audit}\n#oma_axioms main skipping ans\n")
            cwd = f"{top}/fc"
            os.makedirs(cwd)
            write(f"{top}/stateA/scratch/P1.lean", src("by rfl"))
            write(f"{top}/stateB/scratch/P2.lean", src("by native_decide"))
            compare("xfile: outside cwd, rfl", f"{top}/stateA/scratch/P1.lean", cwd)
            compare("xfile: outside cwd, other name, native_decide", f"{top}/stateB/scratch/P2.lean", cwd)
            write(f"{top}/d1/Sol.lean", src("by rfl"))
            write(f"{top}/d2/Sol.lean", src("by sorry"))
            compare("xfile: d1/Sol.lean", "Sol.lean", f"{top}/d1")
            compare("xfile: d2/Sol.lean, sorry", "Sol.lean", f"{top}/d2")
            write(f"{cwd}/OMASubmission_4242.lean", src("by rfl"))
            compare("xfile: OMASubmission_4242, rfl", "OMASubmission_4242.lean", cwd)
            write(f"{cwd}/OMASubmission_4242.lean", src("by sorry"))
            compare("xfile: OMASubmission_4242 again (pid reused), sorry", "OMASubmission_4242.lean", cwd)
        if "state" in cases:
            lib, work = f"{top}/statelib", f"{top}/statework"
            write(f"{lib}/StateMod.lean", "import Lean\nopen Lean Elab Command\n"
                  "initialize stateRef : IO.Ref Nat ← IO.mkRef 0\n"
                  "def bump : IO Nat := do stateRef.modify (·+1); stateRef.get\n"
                  "syntax (name := bumpCmd) \"#bump\" : command\n"
                  "@[command_elab bumpCmd] def elabBump : CommandElab := fun _ => do\n"
                  "  let n ← bump\n  logInfo m!\"bump {n}\"\n")
            subprocess.run([LEAN, "-o", f"{lib}/StateMod.olean", "StateMod.lean"], cwd=lib, check=True)
            write(f"{work}/im1.lean", "import StateMod\n#bump\n#bump\n#eval bump\n")
            write(f"{work}/im2.lean", "import StateMod\n#bump\n#eval bump\n")
            for f in ["im1.lean", "im2.lean", "im2.lean", "im1.lean"]:
                compare(f"state: {f}", f, work, lib)
            srv.stop()
            srv.start()
            compare("state: im2.lean after a restart", "im2.lean", work, lib)
        if "mtime" in cases:
            root, src, work = f"{top}/mroot", f"{top}/msrc", f"{top}/mw"

            def buildm(v, ref=None):
                write(f"{src}/MDep.lean", f"def mVal : Nat := {v}\n")
                subprocess.run([LEAN, "-o", f"{src}/MDep.olean", "MDep.lean"], cwd=src, check=True)
                os.makedirs(root, exist_ok=True)
                shutil.copyfile(f"{src}/MDep.olean", f"{root}/MDep.olean")
                if ref:
                    subprocess.run(["touch", "-r", ref, f"{root}/MDep.olean"], check=True)

            buildm(2)
            shutil.copy2(f"{root}/MDep.olean", f"{top}/ref.olean")
            write(f"{work}/M1.lean", "import MDep\nexample : mVal = 2 := rfl\n")
            write(f"{work}/M2.lean", "import MDep\n-- other bytes\nexample : mVal = 2 := rfl\n")
            compare("mtime: version 2", "M1.lean", work, root)
            time.sleep(2.5)
            compare("mtime: version 2 again (stamps settled)", "M1.lean", work, root)
            buildm(3, f"{top}/ref.olean")
            a, b = os.stat(f"{root}/MDep.olean"), os.stat(f"{top}/ref.olean")
            if (a.st_size, a.st_mtime_ns) != (b.st_size, b.st_mtime_ns):
                failures.append("mtime: the rebuild did not keep size and mtime (test setup)")
            compare("mtime: rebuilt with size and mtime kept", "M1.lean", work, root)
            compare("mtime: rebuilt, new bytes", "M2.lean", work, root)
        if "incl" in cases:
            work = f"{top}/iw"
            body = ('def s : String := include_str "data.txt"\n'
                    '#eval if s == "abc" then pure () else throw (IO.userError "data.txt changed")\n'
                    'theorem t : s.length = 3 := by native_decide\n')
            write(f"{work}/data.txt", "abc")
            write(f"{work}/Inc.lean", body)
            compare("incl: abc", "./Inc.lean", work)
            write(f"{work}/data.txt", "abcd")
            compare("incl: abcd, same bytes", "./Inc.lean", work)
            write(f"{work}/Inc.lean", body + "-- more\n")
            compare("incl: abcd, new bytes", "./Inc.lean", work)
        # last: after a static root changed, every check of this server runs isolated until a restart
        if "static" in cases:
            root = f"{top}/X/.lake/packages/dep/.lake/build/lib/lean"
            src = f"{top}/depsrc"

            def build(v):
                write(f"{src}/Dep/Val.lean", f"def depVal : Nat := {v}\n")
                os.makedirs(f"{root}/Dep", exist_ok=True)
                subprocess.run([LEAN, "-o", f"{root}/Dep/Val.olean", "Dep/Val.lean"], cwd=src, check=True)
                return os.path.getsize(f"{root}/Dep/Val.olean")

            work = f"{top}/sw"
            build(2)
            write(f"{work}/S1.lean", "import Dep.Val\nexample : depVal = 2 := rfl\n")
            write(f"{work}/S2.lean", "import Dep.Val\n\nexample : depVal = 2 := rfl\n")
            compare("static: version 2", "S1.lean", work, root)
            size2 = os.path.getsize(f"{root}/Dep/Val.olean")
            if build(3) != size2:
                failures.append("static: the rebuild changed the size (test setup)")
            time.sleep(STATIC_RECHECK_S)
            # not a false accept: stock's answer, or the server's refusal until it is restarted
            for f in ("S1.lean", "S2.lean"):
                exp, got = stock(f, work, root), srv.lean(f, work, root)
                ok = exp == got
                print(f"{'ok  ' if ok else 'FAIL'} static: rebuilt at the same size, {f}: stock {exp[1]}, leanfast {got[1]}")
                if not ok:
                    print(f"   stock:    {exp[0][-300:]!r}\n   leanfast: {got[0][-300:]!r}")
                    failures.append(f"static {f}")
    finally:
        srv.stop()
        shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + ", ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
