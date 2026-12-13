#!/usr/bin/env python3
"""no_retention must not remove the store's directories, only what they hold: a service unit can bind-mount
STORE/commands read-only (systemd ReadOnlyPaths), and removing a mount point fails with EBUSY. The server
starts on an empty read-only directory (chmod, and a real read-only bind mount in a user namespace where
`unshare -rm` works) and refuses to start while undeletable, readable content remains.

  python3 tests/test_no_retention_ro.py     (LF_SERVER, LEAN as for test_crash)
"""
import json
import os
import shutil
import subprocess
import tempfile
import time

import test_crash as tc


def config(top):
    cfg = os.path.join(top, "cfg.json")
    store = os.path.join(top, "store")
    for d in ("commands", "audit", "pipe-scratch"):
        os.makedirs(os.path.join(store, d), exist_ok=True)
    json.dump({"socket": os.path.join(top, "sock"), "spool": os.path.join(top, "spool"), "store": store,
               "stock_lean": tc.LEAN, "engine": "stock", "concurrency": 1, "warm_headers": 0,
               "no_retention": True}, open(cfg, "w"))
    return cfg, store


def serve(top, cfg, wrap=()):
    log = open(os.path.join(top, "server.log"), "w")
    env = dict(os.environ, LEANFAST_SYSROOT=tc.SYSROOT)
    p = subprocess.Popen([*wrap, tc.SERVER, "serve", "--config", cfg], stdout=subprocess.DEVNULL, stderr=log, env=env)
    for _ in range(200):
        if p.poll() is not None:
            break
        if os.path.exists(os.path.join(top, "sock")):
            r = subprocess.run([tc.SERVER, "ping", "--config", cfg], capture_output=True, text=True, timeout=10)
            if r.stdout.strip() == "pong":
                p.terminate(); p.wait(30)
                return True, open(os.path.join(top, "server.log")).read()
        time.sleep(0.05)
    if p.poll() is None:
        p.terminate(); p.wait(30)
    return False, open(os.path.join(top, "server.log")).read()


def case(name, setup, want_up, wrap=()):
    top = tempfile.mkdtemp(prefix=f"lf-noret-{name}-")
    cfg, store = config(top)
    setup(store)
    up, log = serve(top, cfg, wrap)
    for d in ("commands", "audit", "pipe-scratch"):
        os.chmod(os.path.join(store, d), 0o755)
    ok = up == want_up and os.path.isdir(os.path.join(store, "commands"))
    print(f"{'ok  ' if ok else 'FAIL'} {name}: server {'up' if up else 'refused'} (want {'up' if want_up else 'refused'})")
    if not ok:
        print(log[-1500:])
    shutil.rmtree(top, ignore_errors=True)
    return ok


def main():
    results = []

    def full(store):  # content everywhere: deleted, directories kept
        for d in ("commands", "audit", "pipe-scratch"):
            os.makedirs(os.path.join(store, d, "x"), exist_ok=True)
            open(os.path.join(store, d, "x", "f"), "w").write("submitted")
    results.append(case("writable-with-content", full, True))

    def ro_empty(store):
        os.chmod(os.path.join(store, "commands"), 0o555)
    results.append(case("read-only-empty", ro_empty, True))

    if os.geteuid() != 0:
        def ro_full(store):
            open(os.path.join(store, "commands", "kept"), "w").write("submitted")
            os.chmod(os.path.join(store, "commands"), 0o555)
        results.append(case("read-only-with-content", ro_full, False))

    # a real read-only bind mount (EBUSY on rmdir, EROFS on unlink), where user namespaces allow it
    if subprocess.run(["unshare", "-rm", "true"], capture_output=True).returncode == 0:
        # the wrapper mounts STORE/commands read-only on itself, then execs the server
        def run_bind(name, fill, want_up):
            top = tempfile.mkdtemp(prefix=f"lf-noret-{name}-")
            cfg, store = config(top)
            if fill:
                open(os.path.join(store, "commands", "kept"), "w").write("submitted")
            c = os.path.join(store, "commands")
            wrap = ["unshare", "-rm", "sh", "-c",
                    f'mount --bind "{c}" "{c}" && mount -o remount,ro,bind "{c}" && exec "$0" "$@"']
            up, log = serve(top, cfg, wrap)
            ok = up == want_up and os.path.isdir(c)
            print(f"{'ok  ' if ok else 'FAIL'} {name}: server {'up' if up else 'refused'} (want {'up' if want_up else 'refused'})")
            if not ok:
                print(log[-1500:])
            shutil.rmtree(top, ignore_errors=True)
            return ok
        results.append(run_bind("bind-ro-empty", False, True))
        results.append(run_bind("bind-ro-with-content", True, False))
    else:
        print("skip bind mounts: unshare -rm is not allowed here")
    if not all(results):
        raise SystemExit(1)
    print("all ok")


if __name__ == "__main__":
    main()
