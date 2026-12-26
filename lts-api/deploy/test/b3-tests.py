#!/usr/bin/env python3
# Batch 3 checks, run ON the VM as root (keys from the gateway's keys.json; no secret leaves the VM):
#   python3 -I b3-tests.py [--dev]
# T5 (every host): a running check whose lts-check is SIGKILLed (its tree, not sudo: its EXIT trap never runs) ends
#    "failed" with "no verdict", and by the time the job is final its work dir and its content copy work/c/<sha> are
#    gone (the gateway ran lts-kill's cleanup first). T8 (every host): lts-fcsync's 10 min sweep removes a dead job's
#    work dir, want file and an unheld content copy (fake ones, named b3...).
# --dev only (they change /srv/lts/fc_rev or main's ref for a moment; never on prod):
# T6 /srv/lts/fc_rev not the catalog's meta.upstreamCommit -> fault "formal-conjectures at X, catalog wants Y"; put back.
# T7 a proofs-only commit H on main after the snapshot (made locally in oma.git, the fcsync timer stopped): the same
#    proof at that path without oma_commit, and with an older oma_commit, is rejected "already proved" with
#    env_commit H; a later commit H2 that changes tools/ (trees differ) leaves env_commit at the snapshot. main's ref
#    and the timer are put back.
import hashlib, hmac, json, os, subprocess, sys, time, urllib.error, urllib.request, uuid
DEV = "--dev" in sys.argv; BASE = "http://127.0.0.1:8080"
KEYS = json.load(open("/srv/lts/api/keys.json")); SITE = os.environ.get("SITE_KEY", "lts-1"); SHADOW = "lts-shadow-1"
ST = "/srv/lts/state" if os.path.isdir("/srv/lts/state") else "/srv/lts"
def call(key, m, t, body=None):
    b = b"" if body is None else json.dumps(body).encode(); ts = str(int(time.time()))
    sig = hmac.new(bytes.fromhex(KEYS[key]), f"{ts}.{m}.{t}.{hashlib.sha256(b).hexdigest()}".encode(), hashlib.sha256).hexdigest()
    r = urllib.request.Request(BASE + t, data=b if m != "GET" else None, method=m,
        headers={"content-type": "application/json", "x-lf-key": key, "x-lf-timestamp": ts, "x-lf-signature": sig})
    try:
        with urllib.request.urlopen(r, timeout=90) as x: return x.status, json.loads(x.read() or b"null")
    except urllib.error.HTTPError as e: return e.code, (e.read() or b"")[:300].decode(errors="replace")
def sh(*a, check=True, user=None, env=None):
    cmd = (["sudo", "-u", user] + (["env"] + [f"{k}={v}" for k, v in (env or {}).items()] if env else []) if user else []) + list(a)
    r = subprocess.run(cmd, capture_output=True, text=True)
    if check and r.returncode: raise RuntimeError(f"{a}: {r.returncode} {r.stderr[:300]}")
    return r.stdout.strip()
G = ["git", "-c", "safe.directory=*", "-c", "core.hooksPath=/dev/null", "-C", "/srv/lts/oma.git"]
def git(*a, env=None): return sh(*G, *a, user="lts", env=dict({"GIT_NO_LAZY_FETCH": "1"}, **(env or {})))
head = git("rev-parse", "refs/heads/main")
PATH = "proofs/oeis-a027171.lean"
main_src = git("show", f"{head}:{PATH}") + "\n"
assert main_src.strip(), "cannot read main's proof"
tag = lambda: f"\n-- b3-tests {uuid.uuid4().hex[:8]}\n"
def submit(key, path, content, skip=None, try_s=None, oma=None):
    body = {"client_batch_id": "b3t-" + uuid.uuid4().hex[:10], "files": [{"id": "f0", "path": path, "content": content}]}
    if oma: body["oma_commit"] = oma
    if skip: body["skip_checks"] = skip
    if try_s: body["try_timeout_s"] = try_s
    s, r = call(key, "POST", "/v1/batches", body); assert s in (200, 201, 202), (s, r)
    return r["batch_id"], r["jobs"][0]["job_id"]
def wait(key, bid):
    while True:
        time.sleep(1); _, fin = call(key, "GET", f"/v1/batches/{bid}"); J = fin.get("jobs", [])
        if J and all(j["state"] not in ("queued", "running") for j in J): return J[0]
def run(*a, **k): bid, _ = submit(*a, **k); return wait(a[0], bid)
bad = 0
def chk(ok, msg):
    global bad; bad += not ok; print("OK " if ok else "BAD", msg, flush=True)
def brief(r): return json.dumps({k: r.get(k) for k in ("verdict", "shadow", "failed_check", "reason", "env_commit", "snapshot_commit")})[:400]

# ---- T5: SIGKILLed lts-check ----
slow = main_src.replace(":= by\n", ":= by\n  sleep 70000\n", 1); assert slow != main_src
bid, jid = submit(SHADOW, PATH, slow + tag(), ["shortest"], try_s=150)
W = f"{ST}/work/{jid}"; t0 = time.time(); cd = pid = None
while time.time() - t0 < 120:
    try: cd = open(f"{W}/cd").read().strip(); pid = int(open(f"{W}/pid").read())
    except (OSError, ValueError): time.sleep(0.2); continue
    break
chk(bool(cd and pid), f"T5 the check reached Lean (work dir names its content copy) in {time.time() - t0:.0f} s")
if cd and pid:
    time.sleep(1)
    def tree(p):
        out = [p]
        for c in sh("ps", "-o", "pid=", "--ppid", str(p), check=False).split(): out += tree(int(c))
        return out
    # (its descendants stopped until the tree stops growing, then lts-check itself SIGKILLed first, as the OOM killer
    # would; lts-check itself is never stopped: sudo stops itself when its command stops, and would hold the pipes)
    ps = {pid}
    while True:
        new = set(tree(pid)) - ps
        if not new: break
        for p in new: subprocess.run(["kill", "-STOP", str(p)], capture_output=True)
        ps |= new
    for p in [pid] + sorted(ps - {pid}): subprocess.run(["kill", "-KILL", str(p)], capture_output=True)
    print("T5 killed lts-check's tree:", len(ps), "processes")
    j = None; seen_after = []
    while True:
        st_, fin = call(SHADOW, "GET", f"/v1/batches/{bid}")
        if not isinstance(fin, dict): print("T5 poll", st_, str(fin)[:120]); time.sleep(1); continue
        j = fin["jobs"][0]
        if j["state"] not in ("queued", "running"):
            seen_after = [x for x in (W, f"{ST}/work/c/{cd}", f"{ST}/work/c/{cd}.lock") if os.path.exists(x)]; break
        time.sleep(1.05)
    r = j.get("result") or {}
    print("T5", j["state"], brief(r), "| left at final:", seen_after)
    chk(j["state"] == "failed" and r.get("verdict") == "fault" and "no verdict" in (r.get("reason") or ""), "T5 SIGKILLed checker: failed, fault 'no verdict'")
    chk(not seen_after, "T5 work dir and content copy gone when the job is final")

# ---- T8: fcsync's sweep ----
fake = "j_b3" + uuid.uuid4().hex[:22]; fd = f"{ST}/work/{fake}"; fh = "b3" + hashlib.sha256(fake.encode()).hexdigest()[2:]
sh("mkdir", "-p", fd, f"{ST}/work/c/{fh}", user="lts"); sh("sh", "-c", f"echo 999999 > {fd}/pid; : > {ST}/work/c/{fh}.lock; : > {ST}/fcwant/{fake}", user="lts")
old = time.time() - 300
for p in (fd, f"{ST}/work/c/{fh}", f"{ST}/work/c/{fh}.lock"): os.utime(p, (old, old))
if os.path.exists(f"{ST}/.worksweep"): os.utime(f"{ST}/.worksweep", (old - 600, old - 600))
out = sh("/srv/lts/bin/lts-fcsync", user="lts", check=False)
left = [p for p in (fd, f"{ST}/work/c/{fh}", f"{ST}/work/c/{fh}.lock", f"{ST}/fcwant/{fake}") if os.path.exists(p)]
print("T8 fcsync:", out.replace("\n", " | ")[:300])
chk(not left, f"T8 lts-fcsync swept a dead job's work dir, want file and content copy (left: {left})")

if DEV:
    # ---- T6: fc_rev ----
    F = "/srv/lts/fc_rev"; had = os.path.exists(F); prev = open(F).read() if had else None
    try:
        with open(F + ".tmp", "w") as f: f.write("0" * 40 + "\n")
        os.chmod(F + ".tmp", 0o644); os.replace(F + ".tmp", F)
        r = run(SHADOW, PATH, main_src + tag(), ["shortest"]).get("result") or {}
        print("T6", brief(r))
        chk(r.get("verdict") == "fault" and "formal-conjectures at 0000000000000000000000000000000000000000, catalog wants" in (r.get("reason") or ""),
            "T6 fc_rev not the catalog's: fault naming both commits")
    finally:
        if had:
            with open(F + ".tmp", "w") as f: f.write(prev)
            os.chmod(F + ".tmp", 0o644); os.replace(F + ".tmp", F)
        else: os.remove(F)
    r = run(SHADOW, PATH, main_src + tag(), ["shortest"]).get("result") or {}
    chk(r.get("verdict") == "accepted", f"T6 fc_rev put back: accepted again ({brief(r)[:120]})")
    # ---- T7: proofs-only main commit ----
    subprocess.run(["systemctl", "stop", "lts-fcsync.timer"], check=True)
    try:
        while subprocess.run(["systemctl", "is-active", "--quiet", "lts-fcsync.service"]).returncode == 0: time.sleep(1)
        M = git("rev-parse", "refs/heads/main"); snap = os.path.basename(os.path.realpath(f"{ST}/fcmain"))
        trees = lambda c: git("ls-tree", c, "--", "tools", "data", "statements", "reductions", "content/proposals", "content/physics/problems")
        chk(trees(M) == trees(snap), f"T7 precondition: main {M[:10]} has the snapshot's ({snap[:10]}) trees")
        idx = f"/tmp/b3idx.{os.getpid()}"; IE = {"GIT_INDEX_FILE": idx}
        IDENT = ["-c", "user.name=b3-tests", "-c", "user.email=b3-tests@invalid"]
        P7 = f"proofs/b3test-{uuid.uuid4().hex[:8]}.lean"; src7 = main_src + tag()
        blob = subprocess.run(["sudo", "-u", "lts"] + G + ["hash-object", "-w", "--stdin"], input=src7, capture_output=True, text=True, check=True).stdout.strip()
        git("read-tree", M, env=IE); git("update-index", "--add", "--cacheinfo", f"100644,{blob},{P7}", env=IE)
        Hc = git(*IDENT, "commit-tree", git("write-tree", "--missing-ok", env=IE), "-p", M, "-m", "b3-tests: proofs only")
        tblob = subprocess.run(["sudo", "-u", "lts"] + G + ["hash-object", "-w", "--stdin"], input="b3\n", capture_output=True, text=True, check=True).stdout.strip()
        git("update-index", "--add", "--cacheinfo", f"100644,{tblob},tools/b3-test.txt", env=IE)
        H2 = git(*IDENT, "commit-tree", git("write-tree", "--missing-ok", env=IE), "-p", Hc, "-m", "b3-tests: tools")
        sh("rm", "-f", idx)
        try:
            git("update-ref", "refs/heads/main", Hc, M)
            r = run(SITE, P7, src7).get("result") or {}
            print("T7a", brief(r))
            chk(r.get("failed_check") == "shortest" and "already proved" in (r.get("reason") or "") and r.get("env_commit") == Hc
                and r.get("snapshot_commit") == snap, "T7a no oma_commit: runs as the proofs-only head, 'already proved'")
            r = run(SITE, P7, src7, oma=M).get("result") or {}
            print("T7b", brief(r))
            chk(r.get("failed_check") == "shortest" and r.get("env_commit") == Hc, "T7b older oma_commit: runs as the head, 'already proved'")
            git("update-ref", "refs/heads/main", H2, Hc)
            r = run(SITE, P7, src7).get("result") or {}
            print("T7c", brief(r))
            chk(r.get("env_commit") == snap and r.get("failed_check") != "shortest", "T7c head with other trees: env_commit stays the snapshot's")
        finally:
            cur = git("rev-parse", "refs/heads/main")
            if cur in (Hc, H2): git("update-ref", "refs/heads/main", M, cur)
            print("T7 main put back:", git("rev-parse", "refs/heads/main") == M)
    finally:
        subprocess.run(["systemctl", "start", "lts-fcsync.timer"], check=True)
print("B3TESTS", "PASS" if not bad else f"FAIL {bad}"); sys.exit(1 if bad else 0)
