#!/usr/bin/env python3
"""Native library code for imported modules (docs/native-libs.md), on the stand-in libraries native/testlib.

  LF_ENGINE=BUILD/lfengine-static [LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast] python3 tests/test_native.py

The engine must be the static build with the patched interpreter (`LF_STATIC_LEAN=1
LF_LEANCPP_ARCHIVE=... lean/build.sh`). LF_NATIVE_WS names a Lake workspace of native/testlib that is
already built; without it the test builds one with `lake build`.

1. `linux/build-native-lib.py` builds the library from Lake's C; its report names the `extern` declaration.
   A module that calls Lake (which the server does not have as native code) and a module that calls
   that module are left out; a module that only imports them stays, and all three answer as stock
   (`native/tests/files/t_lake.lean`).
2. Switch on (LEANFAST_NATIVE_LIBS), one engine process: every file of native/tests/files, perf and guard
   gets stock's output and exit code. A command near its heartbeat limit is elaborated again
   interpreted ("heartbeats"), and only that command: the heartbeats of its proof task are not charged
   to the commands elaborated meanwhile. The name guard: after a file that runs `TL.burnData`
   natively, a file that declares its own `TL.burnData` gets its own function's answer.
   native/tests/rerun, what is elaborated twice (`nativeReruns`, `nativeRerunMs`): nothing in a file
   with two heavy proofs under the margin and ten cheap commands, nothing for a proof under a limit
   raised for it (`set_option maxHeartbeats n in`), nothing in a file with ten ordinary errors, nothing
   for "maximum recursion depth has been reached" (Lean code counts that depth, the same in both
   modes); a command that reports a heartbeat timeout is ("error").
3. Files that print a heartbeat count: the command is elaborated again interpreted ("heartbeat count
   read"); the count printed is the interpreter's. It is within 3 % of stock's, not equal: in a process
   that has run other checks the interpreter's own count is that much lower, with or without the
   library (what earlier checks looked up and evaluated is not done again).
4. Time: the same files with the switch off (interpreted) and on, each in a fresh process.
5. First imports at the same time: four files that import the libraries, checked at once by a fresh
   process, three times.
6. LEANFAST_NATIVE_SHADOW=1 with LEANFAST_NATIVE_LOG: every command's heartbeats native and interpreted;
   native code never uses more.
7. LEANFAST_NATIVE_MARGIN=0: every command is elaborated again; the output is stock's.
8. A library whose manifest does not fit (other toolchain; a module file of another size) is not loaded,
   and the output is stock's.
9. Header images (LEANFAST_IMAGES): an image written with the switch off is not used with the switch on
   and the other way round (the library's fingerprint is part of the image's identity); an image
   written with the switch on is used by the next process with the same library, natively.
10. Two modules of one package that declare the same name, and so define the same symbol
   (native/testdup: `Dup.f` in D.Main, D.Alt and Cache.Lean, three bodies). The script keeps the one
   more modules depend on, leaves out the other with the modules that use it, and prints the symbol
   with both modules in report.txt and on stderr; `Cache` and `Cache.*` are left out by default; a
   --require module that is left out stops the build with exit code 3 and no manifest. The modules
   that share the symbol and are not in the library are in the manifest's `shadowed` list: a check
   that imports one runs interpreted and prints its own module's answer, not the library's.
11. With LF_SERVER and LF_CLIENT: the same files through leanfastd, switch off and on; `status` shows
   the library; the verdict log has the statistics: r_cheap and r_errors without a second run.
"""
import json, os, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)
os.environ.pop("LEANFAST_NATIVE_LIBS", None)
from lfharness import LEAN, ENGINE, Engine, run_one, run_many, stock  # noqa: E402

SYSROOT = os.path.dirname(os.path.dirname(os.path.abspath(LEAN)))
T = os.path.join(ROOT, "native/tests")
failures = []


def ok(cond, what):
    print(("ok   " if cond else "FAIL ") + what, flush=True)
    if not cond:
        failures.append(what)


def lake_build(src, ws):
    shutil.copytree(os.path.join(ROOT, src), ws)
    subprocess.run(["nice", os.path.join(SYSROOT, "bin/lake"), "build", "-R"], cwd=ws, check=True,
                   env=dict(os.environ, PATH=os.path.join(SYSROOT, "bin") + ":" + os.environ["PATH"]))
    return ws


def workspace(top):
    return os.environ.get("LF_NATIVE_WS") or lake_build("native/testlib", os.path.join(top, "ws"))


def duplicates(top):
    """Part 10."""
    ws = lake_build("native/testdup", os.path.join(top, "dup"))
    os.environ["LEAN_PATH"] = f"{ws}/.lake/build/lib/lean"
    script = [sys.executable, "-I", os.path.join(ROOT, "linux/build-native-lib.py"), "--toolchain", SYSROOT, "--jobs", "2"]

    def build(name, *opts):
        out = os.path.join(top, name)
        r = subprocess.run(script + list(opts) + ["--out", out, ws], capture_output=True, text=True)
        report = open(os.path.join(out, "report.txt")).read() if os.path.exists(os.path.join(out, "report.txt")) else ""
        mf = os.path.join(out, "manifest.json")
        return r, report, json.load(open(mf)) if os.path.exists(mf) else {}, out

    kept = ["D.Main", "D.UseMain1", "D.UseMain2", "D.UseMain3"]
    line = "duplicate: lp_dup_Dup_f and 1 more: defined by D.Alt (left out) and by D.Main (stays)"
    r, report, manifest, lib = build("dlib")
    ok(r.returncode == 0 and sorted(m["name"] for m in manifest.get("modules", [])) == kept
       and "left out: D.Alt: defines lp_dup_Dup_f, which D.Main defines too; D.Main stays: 3 modules depend on it, 2 on this one" in report
       and "left out: D.UseAlt: refers to lp_dup_Dup_f of D.Alt, which is left out" in report
       and "left out: D.OnlyAlt: refers to lp_dup_Dup_onlyAlt of D.Alt, which is left out" in report,
       f"duplicate symbol: the module more modules depend on stays, the other goes with its users ({r.stdout.strip().splitlines()[-2:]}{r.stderr[-300:] if r.returncode else ''})")
    ok(line in report and "build-native-lib: " + line in r.stderr, "duplicate symbol: named with both modules in report.txt and on stderr")
    ok("left out: Cache.Lean: excluded by default" in report and manifest.get("shadowed") == ["Cache.Lean", "D.Alt"]
       and manifest.get("version") == 3,
       f"Cache.* is left out by default; shadowed modules in the manifest: {manifest.get('shadowed')}")
    r2, report2, manifest2, _ = build("dlib-cache", "--no-default-exclude")
    ok(r2.returncode == 0 and sorted(m["name"] for m in manifest2.get("modules", [])) == kept
       and "left out: Cache.Lean: defines lp_dup_Dup_f, which D.Main defines too; D.Main stays: 3 modules depend on it, 0 on this one" in report2
       and "duplicate: lp_dup_Dup_f and 1 more: defined by Cache.Lean (left out) and by D.Main (stays)" in report2
       and manifest2.get("shadowed") == ["Cache.Lean", "D.Alt"],
       "--no-default-exclude: of three definers one stays")
    shutil.copytree(lib, os.path.join(top, "dlib-req"), ignore=shutil.ignore_patterns("obj"))
    r3, report3, manifest3, _ = build("dlib-req", "--require", "D.OnlyAlt", "--require", "D.UseMain2")
    want = "REQUIRED MODULE LEFT OUT: D.OnlyAlt: through D.Alt: defines lp_dup_Dup_f, which D.Main defines too"
    ok(r3.returncode == 3 and want in r3.stderr and want in report3 and "NO LIBRARY WRITTEN" in r3.stderr and manifest3 == {}
       and "D.UseMain2" not in r3.stderr,
       f"--require: a required module that is left out stops the build, exit code {r3.returncode}, no manifest")
    r4, _, manifest4, _ = build("dlib-req2", "--require", "D.UseMain2")
    ok(r4.returncode == 0 and len(manifest4.get("modules", [])) == 4, "--require: a required module that stays")
    e = engine(top, "dup", LEANFAST_NATIVE_LIBS=lib)
    try:
        for f, mode in (("d_main.lean", "native"), ("d_alt.lean", "interp"), ("d_cache.lean", "interp"), ("d_main.lean", "native")):
            st = same(e, "dup", f, "duplicate symbol")
            ok(st.get("nativeMode") == mode, f"{f}: {mode}" + ("" if mode == "native" else ": its module shares a symbol with a library module"))
    finally:
        e.close()


def engine(top, name, **env):
    """A fresh engine process with a store of its own and `env` added to its environment."""
    old = {k: os.environ.get(k) for k in env}
    os.environ.update(env)
    try:
        return Engine(os.path.join(top, "store-" + name))
    finally:
        for k, v in old.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def same(eng, d, f, label):
    rec, exp, got = run_one(eng, f, os.path.join(T, d))
    st = rec.get("stats") or {}
    ok(rec["outcome"] == "same", f"{label}: {d}/{f} = stock ({rec['outcome']}; {st.get('nativeMode')!r}, "
       f"{st.get('nativeModules')} modules, again {st.get('nativeReruns')} {st.get('nativeWhy')}, {st.get('totalMs')} ms)")
    return st


def main():
    top = tempfile.mkdtemp(prefix="lfnative-")
    try:
        run(top)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print(f"{len(failures)} failures" if failures else "all ok", flush=True)
    sys.exit(1 if failures else 0)


def run(top):
    ws = workspace(top)
    os.environ["LEAN_PATH"] = f"{ws}/.lake/build/lib/lean:{ws}/tb/.lake/build/lib/lean"
    lib = os.path.join(top, "lib")
    r = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "linux/build-native-lib.py"), "--toolchain", SYSROOT,
                        "--jobs", "2", "--package", os.path.join(ws, "tb"), "--out", lib, ws],
                       capture_output=True, text=True)
    manifest = json.load(open(os.path.join(lib, "manifest.json"))) if r.returncode == 0 else {}
    n_mods = len(manifest.get("modules", []))
    report = open(os.path.join(lib, "report.txt")).read() if r.returncode == 0 else r.stdout + r.stderr
    ok(r.returncode == 0 and n_mods == 15 and "2 left out" in report, f"library built: {n_mods} modules ({r.stdout.strip().splitlines()[-2:]})")
    ok("left out: TK.UsesLake: refers to l_Lake_toUpperCamelCaseString, which neither" in report
       and "left out: TK.Calls: refers to lp_tl_TK_camel of TK.UsesLake" in report
       and {"TK", "TK.Near"} <= {m["name"] for m in manifest.get("modules", [])},
       "left out: the module that calls Lake and the module that calls it; the module that imports them stays")
    ok("extern: TB.Impl: lp_tb_TB_gcdExt___boxed" in report, "report names the extern declaration")
    perf = sorted(f for f in os.listdir(os.path.join(T, "perf")) if f.endswith(".lean"))
    hbs = sorted(f for f in os.listdir(os.path.join(T, "heartbeat")) if f.endswith(".lean"))

    # 2. switch on, one process
    on = engine(top, "on", LEANFAST_NATIVE_LIBS=lib)
    t_on = {}
    try:
        st = same(on, "files", "t_basic.lean", "on")
        ok(st.get("nativeMode") == "native" and st.get("nativeModules") == 13 and st.get("nativeReruns") == 0,
           "t_basic ran library code natively; its failing commands were not elaborated again")
        same(on, "files", "warm.lean", "on")
        st = same(on, "files", "t_lake.lean", "on")
        ok(st.get("nativeMode") == "native" and st.get("nativeModules") == 2, "t_lake: the modules that stay run natively")
        for f in perf:
            st = same(on, "perf", f, "on")
            t_on[f] = st.get("totalMs", 0)
            if f == "p_burn_expr.lean":
                ag = st.get("nativeAgain") or []
                ok(st.get("nativeWhy") == ["heartbeats"] and len(ag) == 1 and 0 < ag[0]["native"] <= ag[0]["interp"]
                   and st.get("nativeRerunMs", 0) > 0,
                   f"p_burn_expr: the command over the heartbeat margin, and no other, elaborated again interpreted; "
                   f"both counts and the time in the statistics: {ag}, {st.get('nativeRerunMs')} ms")
        st = same(on, "guard", "g_full.lean", "on")
        ok(st.get("nativeMode") == "native", "g_full ran TL.burnData natively")
        same(on, "guard", "g_subset.lean", "on (its own TL.burnData, not the library's)")
        same(on, "guard", "g_none.lean", "on")
        for f, want in (("r_cheap.lean", []), ("r_raised.lean", []), ("r_errors.lean", []), ("r_recdepth.lean", []),
                        ("r_timeout.lean", ["error"])):
            st = same(on, "rerun", f, "on")
            ok(st.get("nativeMode") == "native" and st.get("nativeReruns") == len(want) and st.get("nativeWhy") == want
               and (st.get("nativeRerunMs", 0) > 0) == bool(want),
               f"{f}: elaborated again: {st.get('nativeReruns')} {st.get('nativeWhy')}, {st.get('nativeRerunMs')} ms "
               f"(largest count of a command {st.get('nativeHbMax')})")

        # 3. heartbeat counts
        for f in hbs:
            d = os.path.join(T, "heartbeat")
            exp = stock(f, d)
            got = on.check(f, d)
            num = re.compile(r"(?<=heartbeats: )\d+")
            a, b = [int(x) for x in num.findall(exp["out"])], [int(x) for x in num.findall(got.get("out", ""))]
            close = len(a) == len(b) > 0 and all(abs(x - y) <= max(100, x * 3 // 100) for x, y in zip(a, b))
            st = got.get("stats") or {}
            ok(close and num.sub("N", exp["out"]) == num.sub("N", got.get("out", "")) and got.get("code") == exp["code"]
               and "heartbeat count read" in st.get("nativeWhy", []),
               f"heartbeat/{f}: stock {a}, here {b}; again {st.get('nativeWhy')}")
    finally:
        on.close()

    # 4. time, interpreted and native, fresh processes
    off = engine(top, "off")
    try:
        t_off = {f: same(off, "perf", f, "off").get("totalMs", 0) for f in perf}
    finally:
        off.close()
    on = engine(top, "on2", LEANFAST_NATIVE_LIBS=lib)
    try:
        t_on = {f: same(on, "perf", f, "on, fresh").get("totalMs", 0) for f in perf}
    finally:
        on.close()
    print("     check time in ms (interpreted -> native): " +
          ", ".join(f"{f[:-5]} {t_off[f]} -> {t_on[f]}" for f in perf), flush=True)
    ok(t_on["p_burn_data.lean"] * 3 < t_off["p_burn_data.lean"] and t_on["p_models.lean"] * 3 < t_off["p_models.lean"],
       "scalar loops are at least 3 times faster natively")

    # 5. first imports at the same time
    for i in range(3):
        e = engine(top, f"once{i}", LEANFAST_NATIVE_LIBS=lib)
        try:
            names = ["p_tauto.lean", "p_models.lean", "p_simproc.lean", "p_macro.lean"]
            recs = run_many(e, names, os.path.join(T, "perf"))
            ok(all(rec["outcome"] == "same" and (rec.get("stats") or {}).get("nativeMode") == "native" for rec, _, _ in recs),
               f"round {i + 1}: four first imports at once = stock, native ({[rec['outcome'] for rec, _, _ in recs]})")
        finally:
            e.close()

    # 6. shadow mode and the log
    log = os.path.join(top, "native.log")
    e = engine(top, "shadow", LEANFAST_NATIVE_LIBS=lib, LEANFAST_NATIVE_SHADOW="1", LEANFAST_NATIVE_LOG=log)
    try:
        for f in ("p_burn_data.lean", "p_burn_meta.lean", "p_tauto.lean", "p_simproc.lean", "p_macro.lean", "p_models.lean"):
            same(e, "perf", f, "shadow")
    finally:
        e.close()
    rows = [json.loads(l) for l in open(log)] if os.path.exists(log) else []
    by = {}
    for row in rows:
        by.setdefault((row["file"], row["line"]), {})[row["mode"]] = row["hb"]
    pairs = {k: v for k, v in by.items() if "native" in v and "interp" in v and v["interp"] > 1000}
    ok(len(pairs) > 20 and all(v["native"] <= v["interp"] for v in pairs.values()),
       f"log: {len(rows)} lines, {len(pairs)} commands with both counts, native <= interpreted in all")
    per = {}
    for (f, _), v in pairs.items():
        a = per.setdefault(os.path.basename(f), [0, 0])
        a[0] += v["native"]; a[1] += v["interp"]
    print("     heartbeats native/interpreted: " + ", ".join(f"{f[:-5]} {a}/{b} = {a / b:.3f}" for f, (a, b) in sorted(per.items())), flush=True)

    # 7. margin 0
    e = engine(top, "margin", LEANFAST_NATIVE_LIBS=lib, LEANFAST_NATIVE_MARGIN="0")
    try:
        st = same(e, "perf", "p_tauto.lean", "margin 0")
        ok("heartbeats" in st.get("nativeWhy", []) and st.get("nativeMode") == "native", "margin 0: elaborated again for heartbeats")
    finally:
        e.close()

    # 8. a library that does not fit is not loaded
    for what in ("toolchain", "size"):
        bad = os.path.join(top, "lib-" + what)
        shutil.copytree(lib, bad, ignore=shutil.ignore_patterns("obj"))
        m = json.load(open(os.path.join(bad, "manifest.json")))
        if what == "toolchain":
            m["toolchain"] = "0" * 40
        else:
            m["modules"][3]["files"][0]["size"] += 8
        json.dump(m, open(os.path.join(bad, "manifest.json"), "w"))
        e = engine(top, "bad-" + what, LEANFAST_NATIVE_LIBS=bad)
        try:
            st = same(e, "perf", "p_tauto.lean", f"manifest with another {what}")
            ok(st.get("nativeMode") == "" and "not loaded" in e.stderr_tail(), f"another {what}: not loaded ({e.stderr_tail().strip()[:160]})")
        finally:
            e.close()

    # 9. header images
    images = os.path.join(top, "images")
    def image_ids():
        return sorted(json.load(open(os.path.join(images, f))).get("toolchain", "").rpartition("|")[2]
                      for f in os.listdir(images) if f.endswith(".json"))
    seen = []
    for i, mode in enumerate(("off", "on", "on", "off")):
        env = dict(LEANFAST_IMAGES=images, LEANFAST_IMAGE_SAVE="sync")
        if mode == "on":
            env["LEANFAST_NATIVE_LIBS"] = lib
        e = engine(top, f"img{i}", **env)
        try:
            st = same(e, "perf", "p_tauto.lean", f"images, switch {mode}")
            seen.append((mode, st.get("nativeMode"), st.get("importMs"), image_ids()))
        finally:
            e.close()
    native_id = [x.startswith("native:") for _, _, _, ids in seen for x in ids]
    ok(native_id == [False, True, True, False] and [m for _, m, _, _ in seen] == ["", "native", "native", ""],
       f"images carry the library's fingerprint and are written anew when it changes: {seen}")

    duplicates(top)
    os.environ["LEAN_PATH"] = f"{ws}/.lake/build/lib/lean:{ws}/tb/.lake/build/lib/lean"

    # 11. through the server
    server, client = os.environ.get("LF_SERVER"), os.environ.get("LF_CLIENT")
    if server and client:
        work = os.path.join(top, "srv")
        os.makedirs(work)
        names = ["p_macro.lean", "p_burn_data.lean", "p_models.lean", "p_tauto.lean", "p_simproc.lean"]
        for f in names:
            shutil.copy(os.path.join(T, "perf", f), work)
        again = ["r_cheap.lean", "r_errors.lean", "r_timeout.lean"]
        for f in again:
            shutil.copy(os.path.join(T, "rerun", f), work)
        names += again
        want = {f: subprocess.run([LEAN, f], capture_output=True, cwd=work) for f in names}
        times = {}
        for mode in ("off", "on"):
            d = os.path.join(top, "srv-" + mode)
            os.makedirs(d)
            cfg = os.path.join(d, "cfg.json")
            json.dump({"socket": os.path.join(d, "sock"), "spool": os.path.join(d, "spool"), "store": os.path.join(d, "store"),
                       "stock_lean": LEAN, "engine": "embedded", "concurrency": 2, "warm_headers": 0, "client_wait_s": 300},
                      open(cfg, "w"))
            env = dict(os.environ, LEANFAST_SYSROOT=SYSROOT)
            if mode == "on":
                env["LEANFAST_NATIVE_LIBS"] = lib
            p = subprocess.Popen([server, "serve", "--config", cfg], stdout=subprocess.DEVNULL,
                                 stderr=open(os.path.join(d, "server.log"), "w"), env=env, cwd=d)
            try:
                for _ in range(600):
                    if os.path.exists(os.path.join(d, "sock")):
                        break
                    time.sleep(0.05)
                for f in names:
                    t = time.time()
                    r = subprocess.run([client, f], capture_output=True, cwd=work, env=dict(os.environ, LEANFAST_CONFIG=cfg))
                    times[mode, f] = int((time.time() - t) * 1000)
                    ok(r.stdout == want[f].stdout and r.returncode == want[f].returncode, f"server, switch {mode}: {f} = stock")
                status = subprocess.run([server, "status", "--config", cfg], capture_output=True, text=True, timeout=30).stdout
                m = re.search(r'"native":\{[^{}]*\}', status)
                nat = json.loads(m.group(0)[9:]) if m else {}
                ok(nat.get("modules") == (n_mods if mode == "on" else 0) and (mode == "off" or nat.get("modules_initialized") == 13),
                   f"server, switch {mode}: status native = {nat}")
                if mode == "on":
                    vd = os.path.join(d, "store", "verdicts")
                    for _ in range(100):
                        lines = [l for f in (os.listdir(vd) if os.path.isdir(vd) else []) for l in open(os.path.join(vd, f))]
                        if len(lines) >= len(names):
                            break
                        time.sleep(0.1)
                    for f, want in zip(again, (0, 0, 1)):
                        st = [json.loads(l).get("stats") or {} for l in lines if f in l]
                        ok(len(st) == 1 and st[0].get("nativeMode") == "native" and st[0].get("nativeReruns") == want
                           and (st[0].get("nativeRerunMs", 0) > 0) == bool(want),
                           f"server, switch on: {f}: elaborated again {[(x.get('nativeReruns'), x.get('nativeWhy'), x.get('nativeRerunMs')) for x in st]}")
            finally:
                p.terminate()
                p.wait()
        print("     server, client time in ms, the first with the import (off -> on): " + ", ".join(f"{f[:-5]} {times['off', f]} -> {times['on', f]}" for f in names),
              flush=True)
    else:
        print("     LF_SERVER and LF_CLIENT not set: the server part is not run", flush=True)


if __name__ == "__main__":
    main()
