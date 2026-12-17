#!/usr/bin/env python3
# HTTPS smoke of lts-check-1 after parity-r6: one batch through the public gateway, each verdict against its expectation,
# and the result fields (checks, parity "reviewed" where Lean ran, env_pinned true). Secret read from the key file only.
import hashlib, hmac, json, os, sys, time, urllib.request, uuid
BASE = os.environ["LTS_BASE"]; D = os.environ["LTS_SMOKE_DIR"]
k = json.load(open(os.environ["LTS_KEYFILE"])); KEY, SEC = k["key_id"], k["secret"]
def call(m, t, body=None):
    b = b"" if body is None else json.dumps(body).encode(); ts = str(int(time.time()))
    sig = hmac.new(bytes.fromhex(SEC), f"{ts}.{m}.{t}.{hashlib.sha256(b).hexdigest()}".encode(), hashlib.sha256).hexdigest()
    r = urllib.request.Request(BASE + t, data=b if m != "GET" else None, method=m, headers={"content-type": "application/json", "x-lf-key": KEY, "x-lf-timestamp": ts, "x-lf-signature": sig})
    with urllib.request.urlopen(r, timeout=90) as x: return json.loads(x.read() or b"null")
S = os.path.join(D, "smoke-prod"); tag = f"\n-- lfmarker{uuid.uuid4().hex}\n"; print("MARKER", tag.strip()[3:])
F = [(n, open(f"{S}/{n}.lean.path").read().strip(), open(f"{S}/{n}.lean").read(), open(f"{S}/{n}.lean.expect").read().strip())
     for n in ["short223321", "broken", "autobound", "pr33066"]]
F.append(("big-log", "proofs/mo-100554.lean", open(os.path.join(D, "../v6/deploy-1808/big.lean")).read(), "rejected"))
commit = sys.argv[1]
b = call("POST", "/v1/batches", {"oma_commit": commit, "client_batch_id": "lakesmoke-" + uuid.uuid4().hex[:10],
         "files": [{"id": f"f{i}", "path": p, "content": c + tag} for i, (n, p, c, e) in enumerate(F)]})
bid = b["batch_id"]; print("batch", bid)
while True:
    time.sleep(5); fin = call("GET", f"/v1/batches/{bid}"); J = fin.get("jobs", [])
    if J and all(j["state"] not in ("queued", "running") for j in J): break
bad = 0
for j in J:
    n, p, c, e = F[int(j["id"][1:])]; r = j.get("result") or {}
    ok = r.get("verdict") == e and r.get("env_pinned") is True and isinstance(r.get("checks"), list)
    if r.get("exit_code") is not None and r.get("failed_check") not in ("lint", "shortest"): ok = ok and r.get("parity") == "reviewed"
    bad += not ok
    print("OK " if ok else "BAD", n.ljust(12), r.get("verdict"), "(want", e + ")", "checks", r.get("checks"), "parity", r.get("parity"), "env_pinned", r.get("env_pinned"),
          "env", str(r.get("env_commit"))[:10], "|", str(r.get("reason"))[:90], "| log", len(r.get("log") or ""))
sys.exit(1 if bad else 0)
