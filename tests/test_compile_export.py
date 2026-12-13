#!/usr/bin/env python3
"""Export bytes must depend on this module's imports, even while another header owns the indexes.

Linux VM, rebuilt with LF_STATIC_LEAN=1; LEAN_PATH must include Mathlib and its dependencies:
  LEAN=.../bin/lean LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast \
    python3 tests/test_compile_export.py

LF_EXPORT_IMPORT defaults to Mathlib.Data.Nat.Basic (use Mathlib for the full library).
The fixture adds rare opaque constants and skews just one's imported frequency in another header.
That header is installed first, then held throughout two concurrent exports. Different local maps
also catch leaking the local-frequency cache between exports. All olean/IR parts and stdout are
compared with fresh stock processes. Files and server logs are retained on failure.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

import test_crash as tc


def run(exe, top, args, env=None):
    result = subprocess.run([exe, *args], cwd=top, env=env, capture_output=True, timeout=300)
    if result.returncode != 0:
        raise AssertionError(f"{args}: exit {result.returncode}\n"
                             f"{result.stdout.decode(errors='replace')}"
                             f"{result.stderr.decode(errors='replace')}")
    return result


def artifacts(top, stem):
    return {p.name[len(stem):]: p.read_bytes() for p in top.glob(stem + ".*")}


def verdict(server, name):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        records = []
        for path in Path(server.store, "verdicts").glob("*"):
            if path.is_file():
                for line in path.read_text().splitlines():
                    try:
                        record = json.loads(line)
                    except ValueError:
                        continue
                    if Path(record.get("file", "")).name == name and record.get("code") == 0:
                        records.append(record)
        if records:
            result = max(records, key=lambda r: r.get("ts", 0))
            assert result.get("path") == "engine", result
            return result
        time.sleep(0.02)
    raise AssertionError(f"no engine verdict for {name}")


def main():
    top = Path(tempfile.mkdtemp(prefix="lf-export-"))
    server = None
    holder = None
    passed = False
    try:
        imported = os.environ.get("LF_EXPORT_IMPORT", "Mathlib.Data.Nat.Basic")
        (top / "LfExportBase.lean").write_text(f"""import Lean
import {imported}
opaque lfRareAlpha : Nat → Nat := id
opaque lfRareBeta : Nat → Nat := id
theorem lf_alpha_seed (n : Nat) : lfRareAlpha n = lfRareAlpha n := rfl
theorem lf_beta_seed (n : Nat) : lfRareBeta n = lfRareBeta n := rfl
""")
        skew = "import LfExportBase\n" + "".join(
            f"theorem lf_alpha_skew_{i} (n : Nat) : lfRareAlpha n = lfRareAlpha n := rfl\n"
            for i in range(64)) + (
            # only in the skewed header: a compile that searched this header's index would name it
            "theorem lf_alpha_succ_pos (n : Nat) : 0 < lfRareAlpha n + 1 := Nat.succ_pos _\n")
        (top / "LfExportSkew.lean").write_text(skew)
        env = dict(os.environ, LEAN_PATH=str(top) + os.pathsep + os.environ.get("LEAN_PATH", ""))
        for stem in ("LfExportBase", "LfExportSkew"):
            run(tc.LEAN, top, ["--root=.", "-o", stem + ".olean", stem + ".lean"], env)

        mix = ("theorem lf_export_mix (a b : Nat) : "
               "lfRareAlpha a = lfRareAlpha a ∧ lfRareBeta b = lfRareBeta b := ⟨rfl, rfl⟩\n")
        sources = {
            "ExportA": "import LfExportBase\n" + mix,
            "ExportB": "import LfExportBase\n" + "".join(
                f"theorem lf_beta_local_{i} (n : Nat) : lfRareBeta n = lfRareBeta n := rfl\n"
                for i in range(32)) + mix,
            # a `module` may import only modules (not the non-module LfExportBase): exercise the module-system
            # export path with self-contained public declarations
            "ExportModule": ("module\n"
                             "public opaque lfModAlpha : Nat → Nat := id\n"
                             "public theorem lf_export_module (n : Nat) : lfModAlpha n = lfModAlpha n := rfl\n"),
            # exact?/apply? in a compiled module: the compile holds the indexes alone (Engine.compileFrom) and
            # builds its own from this module's imports, never the skewed header's installed set
            "ExportSearch": "import LfExportBase\n" + mix
                + "theorem lf_search_exact (n : Nat) : 0 < lfRareAlpha n + 1 := by exact?\n"
                + "theorem lf_search_apply (a b : Nat) (h : a < b) : a ≤ b := by apply?\n",
        }
        expected = {}
        for stem, source in sources.items():
            (top / (stem + ".lean")).write_text(source)
            output = top / ("stock_" + stem)
            result = run(tc.LEAN, top, ["--root=.", "-o", output.name + ".olean", stem + ".lean"], env)
            expected[stem] = result.stdout, result.stderr, artifacts(top, output.name)
            assert ".olean" in expected[stem][2]

        (top / "_leanfast_warm.lean").write_text("import LfExportBase\n")
        (top / "prior.lean").write_text("import LfExportSkew\nexample : True := by exact?\n")
        (top / "holder.lean").write_text("""import LfExportSkew
set_option maxHeartbeats 0 in
example : True := by
  run_tac (do
    IO.FS.writeFile "holding" ""
    while !(← (System.FilePath.mk "release").pathExists) do
      IO.sleep 10 : Lean.Elab.Tactic.TacticM Unit)
  exact?
""")
        (top / "release").touch()
        want_holder = run(tc.LEAN, top, ["holder.lean"], env)
        (top / "holding").unlink()
        (top / "release").unlink()
        server = tc.Servers(str(top))
        config = json.loads(Path(server.cfg).read_text())
        config["concurrency"] = 3
        Path(server.cfg).write_text(json.dumps(config))
        # The server also needs the fixture's modules when warming/importing headers.
        old_path = os.environ.get("LEAN_PATH")
        os.environ["LEAN_PATH"] = env["LEAN_PATH"]
        try:
            server.start()
        finally:
            if old_path is None:
                os.environ.pop("LEAN_PATH", None)
            else:
                os.environ["LEAN_PATH"] = old_path
        env["LEANFAST_CONFIG"] = server.cfg
        run(tc.CLIENT, top, ["_leanfast_warm.lean"], env)
        run(tc.CLIENT, top, ["prior.lean"], env)
        prior = verdict(server, "prior.lean")
        assert prior.get("stats", {}).get("indexSrc") in {"built", "derived", "prebuilt"}, prior

        def compare(stem, phase):
            output = f"{phase}_{stem}"
            result = run(tc.CLIENT, top, ["--root=.", "-o", output + ".olean", stem + ".lean"], env)
            stdout, stderr, want = expected[stem]
            assert (result.stdout, result.stderr) == (stdout, stderr), f"{output}: output differs"
            got = artifacts(top, output)
            assert got.keys() == want.keys(), f"{output}: parts {got.keys()} vs {want.keys()}"
            for suffix in want:
                assert got[suffix] == want[suffix], f"{output}{suffix}: bytes differ"
            verdict(server, stem + ".lean")
            print(f"ok {output}: {len(want)} parts, {sum(map(len, want.values()))} bytes identical", flush=True)

        for stem in sources:
            compare(stem, "prior")
        search = verdict(server, "ExportSearch.lean")
        assert search.get("stats", {}).get("indexSrc") == "own", search
        # A header imported later (here all of Mathlib) registers environment extensions (`initialize`) that the
        # warm header's environment was not sized for; writeModule reads every registered extension, so exports on
        # the older header must be padded to the registry (the lake overlay crashed with "invalid environment
        # extension has been accessed").
        late = os.environ.get("LF_EXPORT_LATE_IMPORT", "Mathlib")
        (top / "late.lean").write_text(f"import {late}\nexample : True := trivial\n")
        run(tc.CLIENT, top, ["late.lean"], env)
        for stem in ("ExportA", "ExportModule"):
            compare(stem, "late")
        holder = subprocess.Popen([tc.CLIENT, "holder.lean"], cwd=top, env=env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        deadline = time.monotonic() + 180
        while not (top / "holding").exists():
            assert holder.poll() is None, "index holder exited before the synchronization marker"
            assert time.monotonic() < deadline, "index holder did not reach its command"
            time.sleep(0.02)
        try:
            with ThreadPoolExecutor(max_workers=2) as pool:
                futures = [pool.submit(compare, stem, "concurrent") for stem in ("ExportA", "ExportB")]
                for future in futures:
                    future.result(timeout=300)
            compare("ExportModule", "concurrent")
            assert holder.poll() is None, "holder did not remain active through exports"
        finally:
            (top / "release").touch()
        stdout, stderr = holder.communicate(timeout=60)
        assert (holder.returncode, stdout, stderr) == (0, want_holder.stdout, want_holder.stderr), (
            holder.returncode, stdout, stderr)
        held = verdict(server, "holder.lean")
        assert held.get("stats", {}).get("indexSrc") in {"built", "derived", "prebuilt"}, held
        passed = True
        print("all ok: 9 exports (one with exact?/apply?) after/alongside a different header's installed indexes")
    finally:
        (top / "release").touch()
        if holder is not None and holder.poll() is None:
            holder.kill()
            holder.communicate(timeout=30)
        if server is not None and server.p is not None and server.p.poll() is None:
            server.p.terminate()
            server.p.wait(timeout=30)
        if passed:
            shutil.rmtree(top)
        else:
            print(f"FAIL: files and logs retained in {top}", flush=True)


if __name__ == "__main__":
    main()
