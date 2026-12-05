#!/usr/bin/env python3
"""Item 4(d): what is process-global and leaks from one check into another.

Each scenario runs small files from cases/ in one embedded process, in an order chosen to expose
the leak, and compares every answer with stock `lean` run in a fresh process from cases/.
"""
import os, sys, time
from drive import HERE, Embed, stock

CASES = os.path.join(HERE, "cases")
ids = iter(range(1, 10**6))


def show(tag, got, want):
    if "error" in got:
        print("  %-34s driver error: %s" % (tag, got["error"]))
        return False
    if got["fallback"]:
        print("  %-34s declined: %s" % (tag, (got.get("stats") or {}).get("declined")))
        return False
    ok = got["out"] == want["out"] and got["code"] == want["code"]
    print("  %-34s %s" % (tag, "= stock" if ok else "DIFFERS"))
    if not ok:
        print("      stock : code %s %r" % (want["code"], want["out"][:300]))
        print("      embed : code %s %r" % (got.get("code"), got.get("out", "")[:300]))
    return ok


def run(e, f, tag=None, cwd=None):
    want = stock(f, CASES)
    got = e.check(next(ids), f, cwd)
    show(tag or f, got, want)
    return got


def main():
    only = set(sys.argv[1:])
    want = lambda name: not only or name in only

    if want("cwd"):
        print("working directory, no per-thread directory (process-wide):")
        e = Embed(args=["--no-thread-cwd"], cwd=CASES)
        run(e, "cwd_get.lean", "cwd_get before")
        run(e, "cwd_set.lean")
        # the driver itself reads the file relative to the process's directory, so name it absolutely
        show("cwd_get after another check's setCurrentDir",
             e.check(next(ids), os.path.join(CASES, "cwd_get.lean")), stock("cwd_get.lean", CASES))
        e.close()
        print("working directory, server started in / and no per-thread directory:")
        e = Embed(args=["--no-thread-cwd"], cwd="/")
        want_ = stock("cwd_get.lean", CASES)
        show("cwd_get, request from cases/", e.check(next(ids), "cwd_get.lean", CASES), want_)
        e.close()
        print("working directory, per-thread (default: unshare(CLONE_FS) + chdir to the request's cwd), server started in /:")
        e = Embed(cwd="/")
        show("cwd_get before", e.check(next(ids), "cwd_get.lean", CASES), want_)
        show("cwd_set", e.check(next(ids), "cwd_set.lean", CASES), stock("cwd_set.lean", CASES))
        show("cwd_get after setCurrentDir", e.check(next(ids), "cwd_get.lean", CASES), want_)
        e.close()

    if want("leanpath"):
        print("LEAN_PATH per check (two overlays that define the same module differently):")
        import subprocess, tempfile
        from drive import LEAN
        tmp = tempfile.mkdtemp(prefix="lf-ov-", dir=os.environ.get("TMPDIR"))
        for v in "ab":
            os.makedirs(os.path.join(tmp, v))
            subprocess.run([LEAN, "-o", os.path.join(tmp, v, "Ov.olean"), os.path.join(CASES, "ov", v, "Ov.lean")], check=True)
        pa, pb = os.path.join(tmp, "a"), os.path.join(tmp, "b")
        e = Embed(cwd="/")
        for rnd in range(3):
            ia, ib, ic = next(ids), next(ids), next(ids)
            e.start(ia, "use_ov.lean", CASES, pa)
            e.start(ib, "use_ov.lean", CASES, pb)
            e.start(ic, "use_ov.lean", CASES)
            show("round %d overlay a (concurrent)" % rnd, e.result(ia), stock("use_ov.lean", CASES, lean_path=pa))
            show("round %d overlay b (concurrent)" % rnd, e.result(ib), stock("use_ov.lean", CASES, lean_path=pb))
            show("round %d no LEAN_PATH (concurrent)" % rnd, e.result(ic), stock("use_ov.lean", CASES))
        rel = os.path.relpath(pb, CASES)
        show("relative LEAN_PATH entry", e.check(next(ids), "use_ov.lean", CASES, lean_path=rel),
             stock("use_ov.lean", CASES, lean_path=rel))
        # the same path string, different content: the overlay is rewritten between two checks
        os.replace(os.path.join(pa, "Ov.olean"), os.path.join(pa, "Ov.olean.old"))
        import shutil
        shutil.copy(os.path.join(pb, "Ov.olean"), os.path.join(pa, "Ov.olean"))
        show("overlay a rewritten in place", e.check(next(ids), "use_ov.lean", CASES, lean_path=pa),
             stock("use_ov.lean", CASES, lean_path=pa))
        e.close()

    if want("rand"):
        print("IO.stdGenRef (an IO.Ref created by `initialize`):")
        e = Embed(cwd=CASES)
        run(e, "rand.lean", "rand, first check")
        run(e, "rand.lean", "rand, second check")
        e.close()

    if want("exact"):
        print("exact?/rw? caches (IO.Refs holding a discrimination tree of the imported constants):")
        e = Embed(cwd=CASES)
        run(e, "exact_lean.lean", "exact? with `import Lean` (first)")
        run(e, "exact_init.lean", "exact? with Init only (after)")
        run(e, "rw_lean.lean", "rw? with `import Lean` (first)")
        run(e, "rw_init.lean", "rw? with Init only (after)")
        e.close()
        e = Embed(cwd=CASES)
        run(e, "exact_init.lean", "exact? with Init only (first)")
        run(e, "exact_lean.lean", "exact? with `import Lean` (after)")
        run(e, "rw_init.lean", "rw? with Init only (first)")
        run(e, "rw_lean.lean", "rw? with `import Lean` (after)")
        e.close()

    if want("heartbeats"):
        print("heartbeat counter (thread-local; every check has a fresh thread):")
        e = Embed(cwd=CASES)
        a = run(e, "heartbeats.lean", "heartbeats, first check")
        b = run(e, "heartbeats.lean", "heartbeats, second check")
        print("      embedded first/second: %r / %r" % (a["out"].strip(), b["out"].strip()))
        e.close()

    if want("stdout"):
        print("stdout written by a task (not captured by the command's stream redirection):")
        e = Embed(cwd=CASES)
        run(e, "task_print.lean")
        print("      bytes in the sink: %d; lines on the host's real stdout: %r" % (e.stat()["leaked"], e.leaked))
        run(e, "pool_user.lean", "an innocent check afterwards")
        slow = next(ids)
        e.start(slow, "slow_quiet.lean")
        time.sleep(1.0)
        run(e, "task_print.lean", "task_print during slow_quiet")
        show("slow_quiet (wrote nothing itself)", e.result(slow), stock("slow_quiet.lean", CASES))
        e.close()

    if want("env"):
        print("environment variables (the server's, not the client's):")
        e = Embed(cwd=CASES, env={"LF_CLIENT_VAR": "value-in-the-server"})
        run(e, "env.lean")
        e.close()

    if want("pool"):
        print("task pool (one for the process): tasks that outlive their check hold workers")
        e = Embed(cwd=CASES)
        run(e, "pool_user.lean", "warm")
        alone = e.check(next(ids), "pool_user.lean")["ms"]
        hog = next(ids)
        e.start(hog, "pool_hog.lean")       # 16 tasks of 4 s on a pool of 4: busy for 16 s
        time.sleep(0.5)
        got = e.check(next(ids), "pool_user.lean")
        show("pool_user while another check's tasks hold the pool", got, stock("pool_user.lean", CASES))
        print("      pool_user alone %.0f ms; while pool_hog runs %.0f ms" % (alone, got["ms"]))
        e.result(hog)
        e.close()

    if want("exit"):
        print("IO.Process.exit inside a check:")
        e = Embed(cwd=CASES)
        want_ = stock("exit7.lean", CASES)
        print("      stock: code %s out %r" % (want_["code"], want_["out"]))
        try:
            got = e.check(next(ids), "exit7.lean", timeout=30)
            show("exit7", got, want_)
        except EOFError as ex:
            print("      embedded: THE WHOLE PROCESS EXITED (%s)" % ex)
        e.close()

    if want("overflow"):
        print("stack overflow inside a check (thread stack 16 MB for both):")
        os.environ["LEAN_STACK_SIZE_KB"] = "16384"
        os.environ["LF_TRUTH"] = "/tmp/lf-truth-embed-16m"
        import drive
        drive.TRUTH = "/tmp/lf-truth-embed-16m"
        want_ = drive.stock("overflow.lean", CASES)
        print("      stock: code %s out %r err %r" % (want_["code"], want_["out"][:80], want_["err"][:80]))
        e = Embed(cwd=CASES)
        try:
            got = e.check(next(ids), "overflow.lean", timeout=60)
            show("overflow", got, want_)
        except EOFError as ex:
            print("      embedded: THE WHOLE PROCESS DIED (%s)" % ex)
        e.close()


if __name__ == "__main__":
    main()
