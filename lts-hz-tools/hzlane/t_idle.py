# Unit test: ACCEPT_LANE_IDLE_ONLY in run_claim (mocked hz1 + site; no network). Usage: python3 -I t_idle.py DIR
import sys, os, types, importlib.util
d = sys.argv[1]; sys.path.insert(0, d)
spec = importlib.util.spec_from_file_location("al", os.path.join(d, "accept_lane.py")); al = importlib.util.module_from_spec(spec); spec.loader.exec_module(al)
logs = []; al.log = lambda m: logs.append(m)
def cfg(idle_only=True, shadow_files=20):
    return types.SimpleNamespace(idle_only=idle_only, shadow_files=shadow_files, max_files=200)
class FakeLF:
    def __init__(s, qa, free, room=100): s.qa, s.free, s.room = qa, free, room
    def call(s, m, path, **k):
        if path == "/v1/health": return {"status": 200, "body": {"ok": True, "queued": s.qa, "running": 8 - (s.free or 0), "workers": 8}}
        b = {"room": s.room, "key": {"room": 60}}
        if s.qa is not None: b["queued_all"] = s.qa
        if s.free is not None: b["free_slots"] = s.free
        return {"status": 200, "body": b}
class FakeSite:
    def __init__(s, mode="shadow"): s.mode, s.claims = mode, []
    def post(s, body, **k):
        if body["action"] == "main_state": return 200, {"state": {"commit": "a" * 40}, "acceptMode": s.mode}
        if body["action"] == "claim": s.claims.append(body["n"]); return 200, {"files": [], "claimState": "empty"}
        raise AssertionError(body)
ok = fail = 0
def case(name, qa, free, idle_only=True, mode="shadow", known_mode="shadow", want_n=None, want_r=None):
    global ok, fail
    al.LF = FakeLF(qa, free); site = FakeSite(mode); logs.clear()
    r = al.run_claim(cfg(idle_only), site, 1, {"mode": known_mode})
    got_n = site.claims[0] if site.claims else None
    good = got_n == want_n and (want_r is None or r == want_r)
    ok += good; fail += not good
    print(("ok  " if good else "FAIL"), name, f"claim n={got_n} r={r}", "|", (logs[-1] if logs else "")[:110])
case("queued 3, free 0: skip, shadow wait", 3, 0, want_n=None, want_r="shadow")
case("queued 2, free 4: skip (queue wins)", 2, 4, want_n=None, want_r="shadow")
case("queued 0, free 0: skip", 0, 0, want_n=None, want_r="shadow")
case("queued 0, free 5, shadow 20: claim 5", 0, 5, want_n=5)
case("queued 0, free 8, shadow 20: claim 8", 0, 8, want_n=8)
case("no queued_all field: skip (fail closed)", None, 5, want_n=None)
case("live mode known, queued 1: skip, idle wait", 1, 3, mode="live", known_mode="live", want_n=None, want_r="idle")
case("live, queued 0, free 3: claim min(room, key room) = 60, not capped by free", 0, 3, mode="live", known_mode="live", want_n=60)
case("idle_only off, queued 5: claims as before (20)", 5, 0, idle_only=False, want_n=20)
print(f"pass {ok}, fail {fail}"); sys.exit(1 if fail else 0)
