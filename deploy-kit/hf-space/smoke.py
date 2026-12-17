#!/usr/bin/env python3
"""Smoke test of a running lts Space (or any lts-api gateway) through the HMAC-signed API.

  LTS_BASE=https://<owner>-<space>.hf.space LTS_KEYFILE=/path/key.json python3 -I smoke.py

LTS_KEYFILE: a JSON file {"key_id": "...", "secret": "<hex>"} (the secret is read from that file only, never from the
command line or the environment). The key must be one of the Space's LTS_KEYS_JSON keys; for case 1 it must also be
listed in LTS_SHADOW_KEYS (default lts-shadow-2), else case 1 is skipped.

Cases (all Mathlib-only: the statements import a few small Mathlib modules, not FormalConjectures):
  1 accepted   proofs/oeis-a168494.lean: main's own proof, sent as a shadow batch (skip_checks ["shortest"]) so the
               already-on-main rule is left out: shortest skipped, lint, module build, leanfast, guard, axiom audit
  2 rejected   proofs/mo-450771.lean (no proof on main): a proof that does not typecheck -> rejected at Lean
  3 rejected   proofs/oeis-a168494.lean as a normal batch: already on main -> rejected by the shortest-proof rule
Exit 0 when every verdict is the expected one. First checks after a cold start build the statement modules: allow
a few minutes (LTS_SMOKE_WAIT_S, default 1800).
"""
import hashlib, hmac, json, os, sys, time, urllib.error, urllib.request, uuid

BASE = os.environ.get("LTS_BASE", "http://127.0.0.1:7860").rstrip("/")
k = json.load(open(os.environ["LTS_KEYFILE"], encoding="utf-8"))
KEY, SEC = k["key_id"], bytes.fromhex(k["secret"].strip())
WAIT = int(os.environ.get("LTS_SMOKE_WAIT_S", "1800"))
TAG = f"\n-- lts space smoke {uuid.uuid4().hex[:8]}\n"   # (a fresh file each run: no cached verdict)


def call(method, path, body=None):
    b = b"" if body is None else json.dumps(body).encode()
    ts = str(int(time.time()))
    sig = hmac.new(SEC, f"{ts}.{method}.{path}.{hashlib.sha256(b).hexdigest()}".encode(), hashlib.sha256).hexdigest()
    r = urllib.request.Request(BASE + path, data=b if method != "GET" else None, method=method,
                               headers={"content-type": "application/json", "x-lf-key": KEY, "x-lf-timestamp": ts,
                                        "x-lf-signature": sig})
    try:
        with urllib.request.urlopen(r, timeout=90) as x:
            return json.loads(x.read() or b"null")
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {path}: HTTP {e.code}: {e.read()[:300]!r}")


ACCEPT = """import OMAStatements.S_oeis_a168494

theorem OMA.disproof : ¬ (type_of% @OMA.S_oeis_a168494.main) := fun h =>
  absurd (h 6 (by decide)) (by decide)
"""
BROKEN = """import OMAStatements.S_mo_450771

theorem OMA.solution : type_of% @OMA.S_mo_450771.main := by
  intro n k h
  exact h
"""
CASES = [  # name, path, content, shadow, expected verdict, expected failed_check (None: any)
    ("accepted-shadow", "proofs/oeis-a168494.lean", ACCEPT, True, "accepted", None),
    ("broken-lean", "proofs/mo-450771.lean", BROKEN, False, "rejected", None),
    ("already-on-main", "proofs/oeis-a168494.lean", ACCEPT, False, "rejected", "shortest"),
]

with urllib.request.urlopen(BASE + "/v1/health", timeout=30) as x:
    print("health", x.read().decode().strip())

batches = []
for shadow in (True, False):
    files = [{"id": f"f{i}", "path": p, "content": c + TAG} for i, (n, p, c, s, e, fc) in enumerate(CASES) if s == shadow]
    body = {"client_batch_id": f"space-smoke-{uuid.uuid4().hex[:10]}", "files": files}
    if shadow:
        body["skip_checks"] = ["shortest"]
    # a key not in LTS_SHADOW_KEYS gets 4xx for skip_checks: the shadow case is then skipped
    b = json.dumps(body).encode(); ts = str(int(time.time()))
    sig = hmac.new(SEC, f"{ts}.POST./v1/batches.{hashlib.sha256(b).hexdigest()}".encode(), hashlib.sha256).hexdigest()
    req = urllib.request.Request(BASE + "/v1/batches", data=b, method="POST", headers={"content-type": "application/json",
                                 "x-lf-key": KEY, "x-lf-timestamp": ts, "x-lf-signature": sig})
    try:
        with urllib.request.urlopen(req, timeout=90) as x:
            r = json.loads(x.read())
    except urllib.error.HTTPError as e:
        if shadow and e.code in (400, 403):
            print(f"SKIP shadow case: key {KEY} may not send skip_checks (HTTP {e.code}: add it to LTS_SHADOW_KEYS)")
            continue
        sys.exit(f"POST /v1/batches: HTTP {e.code}: {e.read()[:300]!r}")
    print("batch", r["batch_id"], "shadow" if shadow else "normal", [f["path"] for f in files])
    batches.append((r["batch_id"], shadow))

t0 = time.time(); bad = 0; seen = 0
for bid, shadow in batches:
    while True:
        fin = call("GET", f"/v1/batches/{bid}"); J = fin.get("jobs", [])
        if J and all(j["state"] not in ("queued", "running") for j in J):
            break
        if time.time() - t0 > WAIT:
            sys.exit(f"timeout after {WAIT} s: {[(j.get('id'), j.get('state')) for j in J]}")
        time.sleep(5)
    for j in J:
        n, p, c, s, e, fc = CASES[int(j["id"][1:])]; r = j.get("result") or {}
        ok = r.get("verdict") == e and (fc is None or r.get("failed_check") == fc) and (r.get("shadow") is True) == s
        bad += not ok; seen += 1
        print("OK " if ok else "BAD", n.ljust(16), str(r.get("verdict")).ljust(9), f"(want {e}{'/' + fc if fc else ''})",
              "failed_check", r.get("failed_check"), "checks", r.get("checks"), "parity", r.get("parity"),
              "env", str(r.get("env_commit"))[:10], "pinned", r.get("env_pinned"),
              "lean_ms", r.get("lean_ms"), "build_ms", r.get("build_ms"), "total_ms", r.get("total_ms"),
              "|", str(r.get("reason"))[:160].replace("\n", " "))
        if r.get("verdict") == "fault" and str(r.get("reason", "")).startswith("parity:"):
            print("    (parity gate: main's tools/check.sh is not in /srv/lts/parity_checksh: every accept is a fault until its"
                  " sha256 is reviewed and added to rootfs/srv/lts/parity_checksh, then the Space rebuilt; README, Parity)")
print(f"{seen} verdicts in {time.time() - t0:.0f} s, {bad} unexpected")
sys.exit(1 if bad or not seen else 0)
