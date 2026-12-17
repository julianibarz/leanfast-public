#!/usr/bin/env python3
"""lts-timing: the production timing collector on lts-check-1 (8 Dec 2026).

The batch-pr jobs of lefttosolve2/open-math-agents (tools/oma_timing.sh) each send ONE summary at their end: their stages
(runner wait, setup, open-batch listing, site claims and their parts, checks, pushes), their gh calls grouped by kind
(count, time, failures, rate-limit hits; failed or slow calls one by one) and the token's rate limits at start and end.
This service, behind Caddy at /v1/timing (the checking server's hostname), keeps them with a hard disk bound and answers
an hourly per-stage report. It reads nothing from GitHub, ever.

  POST /v1/timing             a job's summary (signed like the gateway: X-LF-Key / X-LF-Timestamp / X-LF-Signature,
                              any key in LTS_KEYS); at most 2 MB, 120 a minute per key
  GET  /v1/timing/report      ?hours=N (1..168, default 24) [&format=json]: per stage and per hour count, p50, p95, max;
                              runner wait; gh calls by kind; rate limits (signed the same way)
  GET  /v1/timing/health      unsigned: ok and the store's size

Disk: raw summaries in DATA/raw/YYYY-MM-DD.jsonl (one line each, with the receiving time and key), the oldest days
deleted while the raw store is over RAW_CAP_MB (500); nothing written while the disk has under FLOOR_GB (5) free.
Hourly rollups (DATA/rollup/YYYYMMDDHH.json, a few KB each) are written once an hour is complete and kept, so the
history outlives the raw ring. Memory: one summary at a time; the report reads at most 168 hours of raw lines.

Environment: LTS_TIMING_LISTEN (127.0.0.1:8091), LTS_TIMING_DATA (/srv/lts/timing), LTS_KEYS (/srv/lts/api/keys.json),
LTS_TIMING_RAW_CAP_MB (500), LTS_TIMING_FLOOR_GB (5).
"""
import collections, glob, hashlib, hmac, json, os, shutil, sys, threading, time, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SKEW_S = 300
MAX_BODY = 2_000_000
PER_MIN = 120


def env(k, d):
    return os.environ.get(k, d)


DATA = env("LTS_TIMING_DATA", "/srv/lts/timing")
KEYS_PATH = env("LTS_KEYS", "/srv/lts/api/keys.json")
RAW_CAP = int(env("LTS_TIMING_RAW_CAP_MB", "500")) * 1_000_000
FLOOR = int(float(env("LTS_TIMING_FLOOR_GB", "5")) * 1_000_000_000)
LOCK = threading.Lock()          # one writer at a time (appends, pruning, rollups)
SEEN = collections.OrderedDict() # signature -> time (a signature is good once)
RATE = collections.defaultdict(collections.deque)
ROLLED = {"at": 0.0, "hours": set()}   # rollups: at most every 5 minutes; hours already done (or empty) this process


def load_keys():
    with open(KEYS_PATH) as f:
        return {k: bytes.fromhex(v.strip()) for k, v in json.load(f).items()}


def sign(secret: bytes, ts: str, method: str, target: str, body: bytes) -> str:
    msg = f"{ts}.{method.upper()}.{target}.{hashlib.sha256(body).hexdigest()}"
    return hmac.new(secret, msg.encode(), hashlib.sha256).hexdigest()


def authenticate(h, method, target, body):
    """The key id, or None. Keys are read again on each call (a key added or revoked takes effect at once)."""
    key, ts, sig = h.get("X-LF-Key", ""), h.get("X-LF-Timestamp", ""), h.get("X-LF-Signature", "").lower()
    try:
        secret = load_keys().get(key)
        t = int(ts)
    except (OSError, ValueError):
        return None
    if secret is None or abs(time.time() - t) > SKEW_S:
        return None
    if not hmac.compare_digest(sign(secret, ts, method, target, body), sig):
        return None
    now = time.time()
    with LOCK:
        while SEEN and next(iter(SEEN.values())) < now - 2 * SKEW_S:
            SEEN.popitem(last=False)
        if sig in SEEN:
            return None
        SEEN[sig] = now
        q = RATE[key]
        while q and q[0] < now - 60:
            q.popleft()
        if len(q) >= PER_MIN:
            return None
        q.append(now)
    return key


def raw_dir():
    return os.path.join(DATA, "raw")


def roll_dir():
    return os.path.join(DATA, "rollup")


def store_size():
    return sum(os.path.getsize(p) for p in glob.glob(os.path.join(raw_dir(), "*.jsonl")))


def prune():
    files = sorted(glob.glob(os.path.join(raw_dir(), "*.jsonl")))
    size = sum(os.path.getsize(p) for p in files)
    today = time.strftime("%Y-%m-%d", time.gmtime()) + ".jsonl"
    while files and size > RAW_CAP and os.path.basename(files[0]) != today:
        size -= os.path.getsize(files[0])
        os.remove(files[0])
        files.pop(0)


def clean(doc, key):
    """The summary as kept: known fields only, bounded lengths (a sender cannot grow a line past ~2 MB)."""
    if not isinstance(doc, dict):
        raise ValueError("not an object")
    def lst(k, n):
        v = doc.get(k, [])
        return [x for x in v[:n] if isinstance(x, dict)] if isinstance(v, list) else []
    job = doc.get("job") if isinstance(doc.get("job"), dict) else {}
    return {"rx": int(time.time() * 1000), "key": key, "sent": doc.get("sent"), "job": job,
            "stages": lst("stages", 4000), "gh": lst("gh", 500), "gh_slow": lst("gh_slow", 2000), "rate": lst("rate", 4)}


def append(rec):
    os.makedirs(raw_dir(), exist_ok=True)
    if shutil.disk_usage(DATA).free < FLOOR:
        return False
    line = json.dumps(rec, separators=(",", ":")) + "\n"
    with LOCK:
        with open(os.path.join(raw_dir(), time.strftime("%Y-%m-%d", time.gmtime()) + ".jsonl"), "a") as f:
            f.write(line)
        prune()
    return True


def records(since_ms, until_ms=None):
    """Raw summaries received in [since, until)."""
    d0 = time.strftime("%Y-%m-%d", time.gmtime(since_ms / 1000 - 86400))
    for p in sorted(glob.glob(os.path.join(raw_dir(), "*.jsonl"))):
        if os.path.basename(p)[:10] < d0:
            continue
        with open(p) as f:
            for line in f:
                try:
                    r = json.loads(line)
                except ValueError:
                    continue
                if r.get("rx", 0) >= since_ms and (until_ms is None or r["rx"] < until_ms):
                    yield r


def pct(xs, p):
    if not xs:
        return 0
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round(p / 100 * (len(xs) - 1))))]


def summarize(recs):
    """Per stage: n, total s, p50/p95/max s (by the stage's end); jobs: runner wait and setup; gh by kind; rate."""
    st = collections.defaultdict(list)
    wait, setup, jobs = [], [], collections.Counter()
    gh = collections.defaultdict(lambda: [0, 0, 0, 0, 0])   # n, ms, max, fail, limited
    rate = collections.defaultdict(lambda: None)
    for r in recs:
        j = r.get("job") or {}
        kind = str(j.get("job", "?")).split("-")[0]
        jobs[kind] += 1
        start, queued = j.get("start") or 0, j.get("queued") or 0
        if start and queued and 0 <= start - queued < 86400_000:
            wait.append((start - queued) / 1000)
        works = [s for s in r.get("stages", []) if s.get("s") == "work"]
        if start and works:
            setup.append(max(0, works[0].get("b", start) - start) / 1000)
        for s in r.get("stages", []):
            try:
                st[str(s["s"])[:48]].append((s["e"] - s["b"]) / 1000)
            except (KeyError, TypeError):
                pass
        for g in r.get("gh", []):
            a = gh[str(g.get("c", "?"))[:80]]
            a[0] += int(g.get("n", 0)); a[1] += int(g.get("ms", 0)); a[2] = max(a[2], int(g.get("max", 0)))
            a[3] += int(g.get("fail", 0)); a[4] += int(g.get("lim", 0))
        for x in r.get("rate", []):
            for v in x.get("v", []) if isinstance(x.get("v"), list) else []:
                k = v.get("r")
                if k and isinstance(v.get("left"), int):
                    rate[k] = v["left"] if rate[k] is None else min(rate[k], v["left"])
    row = lambda xs: {"n": len(xs), "total_s": round(sum(xs), 1), "p50_s": round(pct(xs, 50), 1),
                      "p95_s": round(pct(xs, 95), 1), "max_s": round(max(xs), 1) if xs else 0}
    return {"jobs": dict(jobs), "runner_wait": row(wait), "setup": row(setup),
            "stages": {k: row(v) for k, v in sorted(st.items(), key=lambda kv: -sum(kv[1]))},
            "gh": {k: {"n": a[0], "total_s": round(a[1] / 1000, 1), "max_s": round(a[2] / 1000, 1), "failed": a[3], "limited": a[4]}
                   for k, a in sorted(gh.items(), key=lambda kv: -kv[1][1])},
            "rate_min_left": {k: v for k, v in rate.items() if v is not None}}


def rollup_hours():
    """Each complete hour with raw data and no rollup yet: its rollup written (kept when the raw days are pruned)."""
    if time.time() - ROLLED["at"] < 300:
        return
    ROLLED["at"] = time.time()
    os.makedirs(roll_dir(), exist_ok=True)
    now_h = int(time.time() // 3600)
    for h in range(now_h - 48, now_h):
        p = os.path.join(roll_dir(), time.strftime("%Y%m%d%H", time.gmtime(h * 3600)) + ".json")
        if h in ROLLED["hours"] or os.path.exists(p):
            continue
        ROLLED["hours"].add(h)
        recs = list(records(h * 3600_000, (h + 1) * 3600_000))
        if not recs:
            continue
        with open(p + ".tmp", "w") as f:
            json.dump({"hour": time.strftime("%Y-%m-%dT%H:00Z", time.gmtime(h * 3600)), **summarize(recs)}, f, separators=(",", ":"))
        os.replace(p + ".tmp", p)


def text(rep, hours):
    out = [f"Left to Solve prod timing, last {hours} h (received {rep['received']} job summaries: "
           + ", ".join(f"{k} {v}" for k, v in sorted(rep['jobs'].items())) + ")", ""]
    f = lambda r: f"{r['n']:>6} {r['total_s']:>10.0f} {r['p50_s']:>8.1f} {r['p95_s']:>8.1f} {r['max_s']:>8.1f}"
    out.append(f"{'stage':<24}{'n':>6} {'total s':>10} {'p50 s':>8} {'p95 s':>8} {'max s':>8}")
    out.append(f"{'runner wait':<24}" + f(rep["runner_wait"]))
    out.append(f"{'setup (start to work)':<24}" + f(rep["setup"]))
    for k, r in rep["stages"].items():
        out.append(f"{k:<24}" + f(r))
    out += ["", f"{'gh call kind':<48}{'n':>7} {'total s':>9} {'max s':>7} {'failed':>7} {'limited':>8}"]
    for k, g in list(rep["gh"].items())[:25]:
        out.append(f"{k:<48}{g['n']:>7} {g['total_s']:>9.0f} {g['max_s']:>7.1f} {g['failed']:>7} {g['limited']:>8}")
    out += ["", "lowest rate limit left seen: " + (", ".join(f"{k} {v}" for k, v in sorted(rep["rate_min_left"].items())) or "none")]
    return "\n".join(out) + "\n"


class H(BaseHTTPRequestHandler):
    server_version = "lts-timing"

    def reply(self, code, obj, ctype="application/json"):
        b = (obj if isinstance(obj, str) else json.dumps(obj, separators=(",", ":"))).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def log_message(self, *a):   # (no per-request log: the journal stays small)
        pass

    def do_GET(self):
        u = urllib.parse.urlsplit(self.path)
        if u.path == "/v1/timing/health":
            return self.reply(200, {"ok": True, "raw_bytes": store_size()})
        if u.path != "/v1/timing/report":
            return self.reply(404, {"error": "not found"})
        if not authenticate(self.headers, "GET", self.path, b""):
            return self.reply(401, {"error": "unauthorized"})
        q = urllib.parse.parse_qs(u.query)
        try:
            hours = max(1, min(168, int(q.get("hours", ["24"])[0])))
        except ValueError:
            hours = 24
        since = int((time.time() - hours * 3600) * 1000)
        recs = list(records(since))
        rep = {"hours": hours, "received": len(recs), **summarize(recs)}
        if q.get("by", [""])[0] == "hour":
            by = collections.defaultdict(list)
            for r in recs:
                by[time.strftime("%Y-%m-%dT%H:00Z", time.gmtime(r["rx"] / 1000))].append(r)
            rep["by_hour"] = {h: summarize(v)["stages"] for h, v in sorted(by.items())}
        if q.get("format", [""])[0] == "json":
            return self.reply(200, rep)
        return self.reply(200, text(rep, hours), "text/plain; charset=utf-8")

    def do_POST(self):
        if urllib.parse.urlsplit(self.path).path != "/v1/timing":
            return self.reply(404, {"error": "not found"})
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            n = -1
        if n < 0 or n > MAX_BODY:
            return self.reply(413, {"error": "body over 2 MB"})
        if self.headers.get("X-LF-Key", "") not in load_keys():   # (before reading the body)
            return self.reply(401, {"error": "unauthorized"})
        body = self.rfile.read(n)
        key = authenticate(self.headers, "POST", self.path, body)
        if not key:
            return self.reply(401, {"error": "unauthorized"})
        try:
            rec = clean(json.loads(body), key)
        except ValueError as e:
            return self.reply(400, {"error": str(e)[:100]})
        if not append(rec):
            return self.reply(507, {"error": "disk under its floor: not kept"})
        try:
            with LOCK:
                rollup_hours()
        except OSError:
            pass
        return self.reply(200, {"ok": True})


def main():
    host, port = env("LTS_TIMING_LISTEN", "127.0.0.1:8091").rsplit(":", 1)
    os.makedirs(raw_dir(), exist_ok=True)
    ThreadingHTTPServer.daemon_threads = True
    srv = ThreadingHTTPServer((host, int(port)), H)
    print(f"lts-timing on {host}:{port}, data {DATA}, raw cap {RAW_CAP // 1_000_000} MB", file=sys.stderr, flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
