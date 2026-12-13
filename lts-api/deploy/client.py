#!/usr/bin/env python3
"""Minimal signed client for the lefttosolve.com checking API (stdlib only).
  python3 client.py BASE_URL KEY_ID SECRET_HEX health
  python3 client.py BASE_URL KEY_ID SECRET_HEX check OMA_COMMIT PATH FILE
  python3 client.py BASE_URL KEY_ID SECRET_HEX batch [--order N] [--try-timeout S] [--client-batch-id ID] [--lease S]
                                                    OMA_COMMIT PATH=FILE [PATH=FILE ...]   (streams events)
  python3 client.py BASE_URL KEY_ID SECRET_HEX capacity
  python3 client.py BASE_URL KEY_ID SECRET_HEX events [AFTER]          (one long-poll of all this key's events)
  python3 client.py BASE_URL KEY_ID SECRET_HEX cancel-job JOB_ID
  python3 client.py BASE_URL KEY_ID SECRET_HEX renew BATCH_ID          (keep a --lease batch alive)
A full queue answers 429 with a Retry-After header and {error, queued_all, limit, retry_after_s}.
"""
import hashlib, hmac, json, sys, time, urllib.request, urllib.parse

def call(base, key, secret, method, target, body=b""):
    ts = str(int(time.time()))
    msg = f"{ts}.{method}.{target}.{hashlib.sha256(body).hexdigest()}".encode()
    sig = hmac.new(bytes.fromhex(secret), msg, hashlib.sha256).hexdigest()
    req = urllib.request.Request(base.rstrip("/") + target, data=body if method != "GET" else None, method=method,
        headers={"content-type": "application/json", "x-lf-key": key, "x-lf-timestamp": ts, "x-lf-signature": sig})
    try:
        with urllib.request.urlopen(req, timeout=90) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"null")

def main():
    base, key, secret, cmd, *rest = sys.argv[1:]
    if cmd == "health":
        print(call(base, key, secret, "GET", "/v1/health"))
    elif cmd == "check":
        commit, path, f = rest
        body = json.dumps({"oma_commit": commit, "path": path, "content": open(f).read()}).encode()
        print(json.dumps(call(base, key, secret, "POST", "/v1/check", body), indent=1))
    elif cmd == "capacity":
        print(json.dumps(call(base, key, secret, "GET", "/v1/capacity"), indent=1))
    elif cmd == "events":
        after = rest[0] if rest else "0"
        print(json.dumps(call(base, key, secret, "GET", f"/v1/events?after={after}&wait=30"), indent=1))
    elif cmd == "cancel-job":
        print(json.dumps(call(base, key, secret, "DELETE", f"/v1/jobs/{rest[0]}"), indent=1))
    elif cmd == "renew":
        print(json.dumps(call(base, key, secret, "POST", f"/v1/batches/{rest[0]}/renew", b"{}"), indent=1))
    elif cmd == "batch":
        # optional queue fields: --order (smaller runs first), --try-timeout (60..3600 s), --client-batch-id (idempotent),
        # --lease (60..7200 s: queued jobs are cancelled when the batch is not polled or renewed for that long; the
        # event long-poll below keeps it alive)
        opts = {}
        flags = {"--order": ("order", int), "--try-timeout": ("try_timeout_s", int), "--client-batch-id": ("client_batch_id", str),
                 "--lease": ("lease_s", int)}
        while rest and rest[0] in flags:
            name, conv = flags[rest[0]]
            opts[name] = conv(rest[1]); rest = rest[2:]
        commit, *pairs = rest
        files = [{"id": p.split("=", 1)[0], "path": p.split("=", 1)[0], "content": open(p.split("=", 1)[1]).read()} for p in pairs]
        st, b = call(base, key, secret, "POST", "/v1/batches", json.dumps({"oma_commit": commit, "files": files, **opts}).encode())
        print(st, json.dumps(b))
        if st == 429:
            sys.exit(f"queue full: retry in {b.get('retry_after_s')} s")
        if st >= 400:
            sys.exit(1)
        bid = b["batch_id"]; after = 0
        while True:
            st, r = call(base, key, secret, "GET", f"/v1/batches/{bid}/events?after={after}&wait=30")
            for e in r["events"]:
                d = e["data"]; res = d.get("result") or {}
                print(e["type"], d.get("path", ""), res.get("verdict", ""), (res.get("reason") or "")[:120], res.get("elapsed_ms", ""))
            after = r["next_after"]
            if r["batch_done"]:
                break

if __name__ == "__main__":
    main()
