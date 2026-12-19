#!/usr/bin/env python3
"""The accept lane (DRAFT, off by default): the site's queue checked on the checking server with no git clone, meant to
run under systemd on the checking box as its own Unix user (docs/accept-lane.md). One cycle:

  capacity  GET /v1/health (unsigned liveness: hz1's busy %, running / workers, queued; logged only) and the signed
            GET /v1/capacity (its top-level room, the key's room as an extra cap: the claim's size) through the PUBLIC
            HTTPS gateway (LEANFAST_URL), with the lane's own gateway key lts-hzlane-1 (tools/leanfast.py: the same
            request signing and answer handling as tools/site_batch_remote.sh). No room: wait.
  mode      'main_state' gives the commit of main the site's index holds (sent as oma_commit) and the site's acceptMode,
            which the site's gate enforces (lib/acceptlane.ts):
              shadow (the site's OMA_ACCEPT_CREDIT off): a SAMPLE only (the GitHub lanes already record their own
                     receipts; hz1's hours are the limit): one claim of min(ACCEPT_LANE_SHADOW_FILES (10), room) every
                     ACCEPT_LANE_SHADOW_INTERVAL (600 s), one slot; every file released at once afterwards (defer with
                     retryAt now, no mark), never rejected, and never sent to hz1 again (ACCEPT_LANE_SHADOW_MAX_CHECKS 1)
              live:  claim size = min(200, room, ACCEPT_LANE_MAX_FILES), one claim (ACCEPT_LANE_INFLIGHT: 1 only)
  claim     the site's queue ('claim', a bearer token scoped to the lane), claim id c<UTC YYYYmmddHHMMSS>hzl<8 hex> (the
            site's claim-time form, so the filing-order holds apply; letters, so it never names a GitHub lane's claim).
            The site caps it (live 200, shadow 20, MAX_BYTES, a lease of an hour) and forces noLocal (hz1's verdict is
            final on this path). Nothing here touches the desk or its lease cap.
  check     each file's bytes, IN MEMORY only (never written to disk), checked against the claim's git blob, then one
            POST /v1/batches (id "s<seq>", order receivedAt ms * 1000 + seq mod 1000, client_batch_id "<claim>-p1",
            try_timeout_s, lease_s), as site_batch_remote.sh sends them; a file whose prerequisite (tools/batch_lib.sh
            prerequisite_of) is in the same claim is not sent (it waits for the prerequisite to reach main). Events are
            polled until every file has a result or ACCEPT_LANE_WAIT_MAX passes; meanwhile the site's claim is renewed
            every ACCEPT_LANE_RENEW_SECONDS and the server's batch every lease / 3.
  verify    each accept's signed receipt {record, sig, key_id} checked HERE against the pinned keys
            (ACCEPT_LANE_RECEIPT_KEYS, the same JSON as the Worker's OMA_HZ1_RECEIPT_KEYS) before it is sent: the record
            in canonical form, a production key id (first 16 hex of sha256 of the key; hz1-test* refused unless
            ACCEPT_LANE_ALLOW_TEST_KEYS=1, tests only), Ed25519 over the record's exact bytes, v 1, alg ed25519, not
            expired, verdict accepted, and seq, path, sha256 and git_blob those of the claimed file. The site checks all
            of it again itself (lib/hzreceipt.ts, lib/acceptshadow.ts): this check only keeps junk off the wire. It
            does NOT compare snapshot_commit with env_commit, nor judge env_commit or the prerequisites' blobs against
            main: that is the site's rule alone (lib/acceptshadow.ts: env_commit main_state's main, or attested its
            ancestor with envOnMain; every prereq blob equal to main_files; admit "ok" from the caller's landing rules),
            which the lane cannot see without a clone. It sends neither envOnMain nor admit: the site decides both for
            a lane accept from its own data (lib/acceptadmit.ts: env_commit recorded in main_sync_hist, the landing
            rules from the facts main_sync.py records) and ignores any the lane would send; a file it cannot admit yet
            is not credited (not_admitted, admit:<code>; docs/accept-lane.md) and goes back below as "defer", no mark.
            It only holds back a file whose prerequisite is in the
            same claim (not on main yet: the site would refuse it).
  accept    the verified accepts in 'accept' calls of at most ACCEPT_LANE_ACCEPT_CHUNK_BYTES (256 KiB; the site reads
            512 KB at most) and 100 files: a file the site answers credited is done (state 'accepted' there, mirrored
            to main later by tools/accept_mirror.sh). Shadow: nothing is credited (would_accept counted), all go back.
  report    every file not credited goes back with 'report' outcome "defer" (no attempt spent), reason "accept lane: ...".
            Live: retryAt now + ACCEPT_LANE_RETRY_SECONDS doubled for each earlier check of that receipt by the lane
            (at most ~6 h); a Lean timeout on the server with "slow" (the site's second-try rule), a check that ran and
            ended with no verdict with "runnerFault"; a rejection whose signed receipt verifies here is reported
            "rejected" with the server's reason (unless ACCEPT_LANE_REJECT=defer or the site's OMA_ACCEPT_LANE_REJECT
            "0"); an unsigned one goes back. Shadow: retryAt now, no mark, no rejection. A receipt the lane has checked
            ACCEPT_LANE_MAX_CHECKS (3; shadow 1) times is never sent to hz1 again: given back at once (shadow) or with
            the longest retryAt (live) for the other lanes (the counts, receipt numbers only, in ACCEPT_LANE_STATE_DIR,
            default systemd's $STATE_DIRECTORY; none: in memory). A report the site refuses for its mode (it changed
            meanwhile, or the accept was turned off: renew and report stay open for a claim in flight) is sent again
            without rejections, then in the other mode's form.
Exits: 0 (off, SIGTERM, the kill switch), 2 (config refused, or the site answers 401: the key unknown or revoked; the
unit does not restart), 3 (another refusal by the site, 403: restarted after RestartSec, bounded by StartLimit).
Stops: SIGTERM/SIGINT: the claim's files given back FIRST (429/5xx retried within ACCEPT_LANE_STOP_BUDGET, 90 s), then
the server batch cancelled, exit 0 (the unit's TimeoutStopSec, 180 s, covers a long poll, the give-back and the
cancel); the site's kill switch (accept_killed, accept_credit_off, accept_shadow_disabled: files given back, exit 0,
systemd leaves it down); the site refusing the key (401: exit 2, no restart; any other refusal: exit 3, restarted). ACCEPT_LANE_ONCE=1: one claim, then
exit (tests, a manual try).

Config, environment only (no secret in the environment: both keys are read from files):
  ACCEPT_LANE_ENABLED          "1" or the lane exits at once (off by default)
  ACCEPT_LANE_SITE             the site, e.g. https://lefttosolve.com (https only)
  ACCEPT_LANE_SITE_KEY_FILE    the site bearer token (default /etc/lts/site-lane.key, 0400)
  LEANFAST_URL                 the checking server's public HTTPS gateway (https only; never a loopback address)
  LEANFAST_KEY_ID              the lane's own gateway key name (default lts-hzlane-1; no grant on any other key)
  LEANFAST_SECRET_FILE         its HMAC secret (default /etc/lts/lts-hzlane-1.key, ltslane 0400, never logged);
                               LEANFAST_SECRET is refused
  ACCEPT_LANE_RECEIPT_KEYS     JSON key_id -> base64 raw Ed25519 public key (pinned; "{}": every accept refused here)
  ACCEPT_LANE_MAX_FILES (200, 1..200), ACCEPT_LANE_INFLIGHT (1; clamped to 1 in code), ACCEPT_LANE_IDLE_SECONDS (60),
  ACCEPT_LANE_ERROR_SECONDS (300), ACCEPT_LANE_WAIT_MAX (2400), ACCEPT_LANE_TRY_TIMEOUT (1800), ACCEPT_LANE_LEASE (900),
  ACCEPT_LANE_RENEW_SECONDS (600), ACCEPT_LANE_RETRY_SECONDS (900, 120..3600), ACCEPT_LANE_REJECT (auto | defer;
  auto: reported in live), ACCEPT_LANE_SHADOW_FILES (10, 1..20), ACCEPT_LANE_SHADOW_INTERVAL (600, 60..86400),
  ACCEPT_LANE_MAX_CHECKS (3, 1..10), ACCEPT_LANE_SHADOW_MAX_CHECKS (1, 1..3), ACCEPT_LANE_STATE_DIR,
  ACCEPT_LANE_ACCEPT_CHUNK_BYTES (262144, 4096..450000), ACCEPT_LANE_STOP_BUDGET (90, 10..600),
  ACCEPT_LANE_IDLE_ONLY (1, the default: no claim while hz1's signed /v1/capacity shows queued_all > 0 or no free
  slots, and a shadow claim is at most its free slots; 0: off), ACCEPT_LANE_STATUS_FILE (optional: a JSON status line, counts and hz1 busy %, rewritten each cycle), ACCEPT_LANE_ONCE.
  Tests only: ACCEPT_LANE_ALLOW_HTTP=1 (http and loopback URLs), ACCEPT_LANE_ALLOW_TEST_KEYS=1, ACCEPT_LANE_ED25519=ref
  (the built-in verifier even with `cryptography` installed).
Every 429 from the site is logged on its own line, "site 429 rate_limited #<count> ...", and counted (site_429 in
the status file).
Logs: ids, paths, hashes, counts and status codes only; never a token, a file's text, or the server's reasons (they
can quote the file); the reasons go to the site in the report, as every lane sends them.
"""
import base64, calendar, hashlib, importlib.util, json, os, re, secrets, signal, sys, threading, time, urllib.error, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
STOP = threading.Event()
STOP_AT = {"t": None, "budget": 90}
LIVE_RETRY_MAX = 21000   # (the site refuses a lane's retryAt past 6 h)
EXIT = {"code": 0}
CLAIM_LOCK = threading.Lock()
LOG_LOCK = threading.Lock()


def log(msg: str):
    with LOG_LOCK:
        print(time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()) + " accept_lane: " + msg, flush=True)


_UNSAFE = re.compile(r"[^A-Za-z0-9_.:-]")


def safe(v, n: int = 40) -> str:
    """A string the site (or anything outside the box) controls, made fit for the log: only [A-Za-z0-9_.:-] kept (any
    other character "?"), at most n characters. Never a newline, a control character or an escape sequence."""
    return _UNSAFE.sub("?", v if isinstance(v, str) else str(v))[:n]


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """A 3xx is never followed: it comes back as urllib.error.HTTPError with its status (not 200: the call fails).
    urllib's default handler follows it and sends the Authorization header again to wherever Location points."""
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


# (the site's requests: no redirects, and no proxy from the environment; tools/leanfast.py has its own, the same)
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect)


def num(name: str, default: int, lo: int, hi: int) -> int:
    v = os.environ.get(name, "").strip()
    n = int(v) if re.fullmatch(r"[0-9]{1,7}", v) else default
    return max(lo, min(hi, n))


def _load_leanfast():
    spec = importlib.util.spec_from_file_location("leanfast", os.path.join(HERE, "leanfast.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


LF = _load_leanfast()

# --- Ed25519 verification (RFC 8032 section 6, the reference verifier; `cryptography` used instead when installed) ----
_P = 2 ** 255 - 19
_Q = 2 ** 252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)


def _add(P, Q):
    A, B = (P[1] - P[0]) * (Q[1] - Q[0]) % _P, (P[1] + P[0]) * (Q[1] + Q[0]) % _P
    C, D = 2 * P[3] * Q[3] * _D % _P, 2 * P[2] * Q[2] % _P
    E, F, G, H = B - A, D - C, D + C, B + A
    return (E * F % _P, G * H % _P, F * G % _P, E * H % _P)


def _mul(s, P):
    Q = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            Q = _add(Q, P)
        P = _add(P, P)
        s >>= 1
    return Q


def _eq(P, Q):
    return (P[0] * Q[2] - Q[0] * P[2]) % _P == 0 and (P[1] * Q[2] - Q[1] * P[2]) % _P == 0


def _xrec(y, sign):
    if y >= _P:
        return None
    x2 = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P) % _P
    if x2 == 0:
        return None if sign else 0
    x = pow(x2, (_P + 3) // 8, _P)
    if (x * x - x2) % _P != 0:
        x = x * _SQRT_M1 % _P
    if (x * x - x2) % _P != 0:
        return None
    if (x & 1) != sign:
        x = _P - x
    return x


def _dec(s: bytes):
    if len(s) != 32:
        return None
    y = int.from_bytes(s, "little")
    sign = y >> 255
    y &= (1 << 255) - 1
    x = _xrec(y, sign)
    return None if x is None else (x, y, 1, x * y % _P)


_GY = 4 * pow(5, _P - 2, _P) % _P
_GX = _xrec(_GY, 0)
_G = (_GX, _GY, 1, _GX * _GY % _P)


def ed25519_verify_ref(pub: bytes, msg: bytes, sig: bytes) -> bool:
    if len(pub) != 32 or len(sig) != 64:
        return False
    A, R = _dec(pub), _dec(sig[:32])
    if A is None or R is None:
        return False
    s = int.from_bytes(sig[32:], "little")
    if s >= _Q:
        return False
    h = int.from_bytes(hashlib.sha512(sig[:32] + pub + msg).digest(), "little") % _Q
    return _eq(_mul(s, _G), _add(R, _mul(h, A)))


def ed25519_verify(pub: bytes, msg: bytes, sig: bytes) -> bool:
    if os.environ.get("ACCEPT_LANE_ED25519") == "ref":   # (tests: the box without `cryptography`)
        return ed25519_verify_ref(pub, msg, sig)
    try:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
        from cryptography.exceptions import InvalidSignature
    except ImportError:
        return ed25519_verify_ref(pub, msg, sig)
    try:
        Ed25519PublicKey.from_public_bytes(pub).verify(sig, msg)
        return True
    except (InvalidSignature, ValueError):
        return False


# --- receipts (lib/hzreceipt.ts, the same rules and reason names) ----------------------------------------------------
KEY_ID_RE = re.compile(r"^[A-Za-z0-9_.:-]{1,64}$")
GATEWAY_KEY_NAME = "lts-hzlane-1"   # (Julian Q7: the lane's own gateway key; its secret stays on hz1)
TEST_KEY_RE = re.compile(r"^hz1-test")
HEX40, HEX64 = re.compile(r"^[0-9a-f]{40}$"), re.compile(r"^[0-9a-f]{64}$")


def _unb64(s):
    if not isinstance(s, str) or not re.fullmatch(r"[A-Za-z0-9+/_-]+={0,2}", s.strip()):
        return None
    t = s.strip().replace("-", "+").replace("_", "/").rstrip("=")
    try:
        return base64.b64decode(t + "=" * (-len(t) % 4), validate=True)
    except ValueError:
        return None


def parse_receipt_keys(v, allow_test=False) -> dict:
    """ACCEPT_LANE_RECEIPT_KEYS as lib/hzreceipt.ts parseReceiptKeys: well-formed entries whose id is the first 16 hex of
    sha256 of the key; a test key id only when allowed. Anything else left out."""
    try:
        m = json.loads(v) if isinstance(v, str) else v
    except ValueError:
        return {}
    out = {}
    if not isinstance(m, dict):
        return out
    for k, raw in m.items():
        b = _unb64(raw)
        if not KEY_ID_RE.match(str(k)) or b is None or len(b) != 32:
            continue
        if TEST_KEY_RE.match(k):
            if allow_test:
                out[k] = b
            continue
        if hashlib.sha256(b).hexdigest()[:16] == k:
            out[k] = b
    return out


def _ints_only(x) -> bool:
    if isinstance(x, bool) or x is None or isinstance(x, str):
        return True
    if isinstance(x, int):
        return abs(x) <= 2 ** 53 - 1
    if isinstance(x, float):
        return False
    if isinstance(x, list):
        return all(_ints_only(v) for v in x)
    if isinstance(x, dict):
        return all(_ints_only(v) for v in x.values())
    return False


def _no_dupes(pairs):
    d = {}
    for k, v in pairs:
        if k in d:
            raise ValueError("duplicate key")
        d[k] = v
    return d


def canonical(x) -> str:
    return json.dumps(x, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


_BIND_CLAIM_RE = re.compile(r"[A-Za-z0-9_]{8,64}")
_CBID_TAIL_RE = re.compile(r"(?:r[0-9]{1,6}-)?p[0-9]{1,6}")


def same_claim_batch(claim, cbid) -> bool:
    """lib/hzreceipt.ts sameClaimBatch: cbid is `<claim>-r<round>-p<part>` or `<claim>-p<part>` of exactly this claim."""
    if not isinstance(claim, str) or not _BIND_CLAIM_RE.fullmatch(claim) or not isinstance(cbid, str):
        return False
    return cbid.startswith(claim + "-") and bool(_CBID_TAIL_RE.fullmatch(cbid[len(claim) + 1:]))


def verify_receipt(rc, keys: dict, seq: int, path: str, sha256: str, git_blob: str, now: float, verdict="accepted", claim=None):
    """(ok, reason, record): lib/hzreceipt.ts verifyReceipt's checks in its order, then this lane's own: the verdict
    expected and the claimed file's git blob."""
    if rc is None:
        return False, "unsigned", None
    if not isinstance(rc, dict):
        return False, "malformed", None
    rec_s, sig, kid = rc.get("record"), rc.get("sig"), rc.get("key_id")
    if not isinstance(rec_s, str) or len(rec_s) > 64000 or not isinstance(sig, str) or not isinstance(kid, str) or not KEY_ID_RE.match(kid):
        return False, "malformed", None
    try:
        rec = json.loads(rec_s, object_pairs_hook=_no_dupes)
    except ValueError:
        return False, "malformed", None
    if not isinstance(rec, dict):
        return False, "malformed", None
    try:
        canon_ok = _ints_only(rec) and canonical(rec) == rec_s
        msg = rec_s.encode("utf-8")
    except (ValueError, UnicodeEncodeError):
        canon_ok = False
    if not canon_ok:
        return False, "not_canonical", rec
    key = keys.get(kid)
    if key is None:
        return False, ("test_key" if TEST_KEY_RE.match(kid) else "unknown_key"), rec
    if rec.get("key_id") != kid:
        return False, "key_mismatch", rec
    s = _unb64(sig)
    if s is None or len(s) != 64 or not ed25519_verify(key, msg, s):
        return False, "bad_sig", rec
    if rec.get("v") != 1 or isinstance(rec.get("v"), bool):
        return False, "bad_version", rec
    if rec.get("alg") != "ed25519":
        return False, "bad_alg", rec
    exp = rec.get("expires")
    if not isinstance(exp, int) or isinstance(exp, bool) or (exp / 1000 if exp > 1e12 else exp) <= now:
        return False, "expired", rec
    if rec.get("path") != path or rec.get("sha256") != sha256:
        return False, "receipt_mismatch", rec
    if rec.get("seq") != seq:
        # (as lib/hzreceipt.ts since b42d56d/8fb28d8: hz1's record seq is hz1's own counter; a record whose seq differs
        # is still this receipt's when it was made for this very claim's batch, with the same git blob)
        rs = rec.get("seq")
        if not isinstance(rs, int) or isinstance(rs, bool) or abs(rs) > 2**53 - 1 \
                or not same_claim_batch(claim, rec.get("client_batch_id")) or rec.get("git_blob") != git_blob:
            return False, "receipt_mismatch", rec
    if rec.get("verdict") != verdict:
        return False, "verdict_mismatch", rec
    if isinstance(rec.get("git_blob"), str) and rec["git_blob"] != git_blob:
        return False, "blob_mismatch", rec
    return True, "", rec


# --- prerequisites (tools/batch_lib.sh prerequisite_of) --------------------------------------------------------------
def prerequisite_of(path: str):
    m = re.match(r"^(statements|reductions|proofs)/(.+)\.lean$", path)
    if not m or m.group(1) == "statements":
        return None
    kind, pid = m.group(1), m.group(2)
    if kind == "reductions":
        target = pid.rsplit(".R", 1)[0] if ".R" in pid else pid
        h = re.fullmatch(r"(.+\.R[0-9]+)\.H[0-9]+", target)
        return f"reductions/{h.group(1)}.lean" if h else f"statements/{target}.lean"
    h = re.fullmatch(r"(.+\.R[0-9]+)\.H[0-9]+", pid)
    return f"reductions/{h.group(1)}.lean" if h else f"statements/{pid}.lean"


def git_blob(data: bytes) -> str:
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


# --- the site -------------------------------------------------------------------------------------------------------
class SiteRefused(Exception):
    """The site refused the lane's key or scope (401/403): stop, never retry (a report refused for the mode: reshaped).
    401 (the key unknown or revoked): exit 2, systemd leaves it down; 403: exit 3, restarted (bounded by StartLimit)."""
    def __init__(self, msg, error="", status=403):
        super().__init__(msg)
        self.error = error
        self.status = status


def stop_left() -> float:
    """Seconds left of the stop budget (from the first time a stop was seen)."""
    if STOP_AT["t"] is None:
        STOP_AT["t"] = time.time()
    return STOP_AT["t"] + STOP_AT["budget"] - time.time()


def pause(sec, must=False) -> bool:
    """Wait before a retry; False: give up. must (a give-back): retried within the stop budget even once stopping."""
    if not STOP.is_set():
        STOP.wait(sec)
        if not STOP.is_set():
            return True
    if not must:
        return False
    left = stop_left()
    if left <= 2:
        return False
    time.sleep(min(sec, left - 2, 10))
    return True


class SiteKilled(Exception):
    """The site's kill switch (accept_killed, accept_credit_off, accept_shadow_disabled): give back and stop."""


KILL_ERRORS = ("accept_killed", "accept_credit_off", "accept_shadow_disabled")


class Site:
    def __init__(self, base: str, token_file: str, stats: dict = None):
        self.base = base.rstrip("/")
        self.token_file = token_file
        self.stats = stats if stats is not None else {}
        self.lock = threading.Lock()

    def _token(self) -> str:
        with open(self.token_file, encoding="utf-8") as f:
            return f.read().strip()

    def _on_429(self, action, ans):
        ra = ans.get("retry_after") if isinstance(ans, dict) else None
        with self.lock:
            self.stats["site_429"] = self.stats.get("site_429", 0) + 1
            n = self.stats["site_429"]
        log(f"site 429 rate_limited #{n} (action {action}, retry_after {ra if isinstance(ra, int) else '?'} s)")
        return ra if isinstance(ra, int) and ra > 0 else 30

    def post(self, body: dict, timeout=60, tries=3, must=False):
        """(status, answer) of POST /api/queue; 429 waits its retry_after, no answer or a 5xx is tried again (3 tries;
        must, a give-back: 8, and within the stop budget once stopping). 401/403 raise SiteRefused; the kill switch's
        errors raise SiteKilled."""
        data = json.dumps(body, separators=(",", ":")).encode()
        st, ans = 0, None
        for t in range(8 if must else tries):
            req = urllib.request.Request(self.base + "/api/queue", data=data, method="POST")
            req.add_header("Content-Type", "application/json")
            req.add_header("Authorization", "Bearer " + self._token())
            try:
                with OPENER.open(req, timeout=min(timeout, max(5, stop_left())) if STOP.is_set() else timeout) as r:
                    st, raw = r.status, r.read()
            except urllib.error.HTTPError as e:
                st, raw = e.code, (e.read() or b"")
            except (urllib.error.URLError, OSError, ValueError):
                st, raw = 0, b""
            try:
                ans = json.loads(raw or b"null")
            except ValueError:
                ans = None
            err = ans.get("error") if isinstance(ans, dict) and isinstance(ans.get("error"), str) else ""
            if err in KILL_ERRORS:
                raise SiteKilled(err)
            if st in (401, 403):
                raise SiteRefused(f"HTTP {st} {safe(err, 40)}", err, st)
            if st == 429:
                wait = min(120, self._on_429(body.get("action"), ans))
            elif st == 0 or st >= 500:
                wait = 5 * (t + 1)
            else:
                break
            if t + 1 >= (8 if must else tries) or not pause(wait, must):
                break
        return st, ans


class Checks:
    """How many times the lane sent each receipt to hz1 (receipt numbers and times only; no path, no text): the bound
    on re-checks. Kept in <state dir>/checks.json (0600) when there is one, entries older than 7 days dropped. Counted
    per mode (key "<mode>:<seq>"): a shadow sample's checks never count against live's bound (as the site's skip marks,
    sub_lane_skip2); an entry of an older state file (no mode) is read as shadow's (the lane never ran live before)."""
    def __init__(self, state_dir: str, name: str = "checks.json"):
        self.path = os.path.join(state_dir, name) if state_dir else ""
        self.lock = threading.Lock()
        self.d = {}
        if self.path:
            try:
                with open(self.path, encoding="utf-8") as f:
                    raw = json.load(f)
                self.d = {(str(k) if ":" in str(k) else "shadow:" + str(k)): [int(v[0]), int(v[1])] for k, v in raw.items()} if isinstance(raw, dict) else {}
            except (OSError, ValueError, TypeError, IndexError):
                self.d = {}

    @staticmethod
    def key(seq, mode) -> str:   # (seq opaque: keyed by its text; the mode: live, else shadow)
        return ("live" if mode == "live" else "shadow") + ":" + str(seq)

    def count(self, seq, mode) -> int:
        with self.lock:
            return self.d.get(self.key(seq, mode), [0, 0])[0]

    def add(self, seqs, mode, step=1):
        now = int(time.time())
        with self.lock:
            for q in seqs:
                k = self.key(q, mode)
                n = self.d.get(k, [0, 0])[0] + step
                if n > 0:
                    self.d[k] = [n, now]
                else:
                    self.d.pop(k, None)
            old = now - 7 * 86400
            self.d = {k: v for k, v in self.d.items() if v[1] >= old}
            if len(self.d) > 50000:
                self.d = dict(sorted(self.d.items(), key=lambda kv: kv[1][1])[-50000:])
            if not self.path:
                return
            try:
                tmp = self.path + ".tmp"
                fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                with os.fdopen(fd, "w", encoding="utf-8") as f:
                    json.dump({str(k): v for k, v in self.d.items()}, f)
                os.replace(tmp, self.path)
            except OSError:
                log("checks: the state file cannot be written (counts kept in memory)")


# --- one claim ----------------------------------------------------------------------------------------------------
class Cfg:
    pass


def defer(seq, reason, retry_s, **flags):
    """A give-back; retry_s 0: released at once (claimable again at once; no mark unless it is a laneSkip in live). Only
    the delay is kept here: retryAt is set when the report is SENT (timed), so a long batch never turns a delayed
    give-back into one the site sees as immediate (r2: a defer built before a 14-minute batch was refused in live)."""
    marks = {k: True for k, v in flags.items() if v} if retry_s > 0 else {}
    return {"seq": seq, "outcome": "defer", "reason": ("accept lane: " + reason)[:300], "_delay": retry_s, **marks}


def skip(row, live=False):
    """The lane is done with this receipt: released at once with laneSkip (the site marks it, so no lane claim takes it
    again and the GitHub lanes take it at once). No slow/runnerFault mark: a skip row carries none, in any mode."""
    r = {k: v for k, v in row.items() if k in ("seq", "outcome", "reason")}
    return {**r, "_delay": 0, "laneSkip": True}


def timed(rows):
    """The rows as sent: each defer's retryAt from its delay, now."""
    now = time.time()
    out = []
    for r in rows:
        r = dict(r)
        d = r.pop("_delay", None)
        if d is not None:
            r["retryAt"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now + d))
        out.append(r)
    return out


def retry_for(cfg, mode, prior=0):
    """The give-back delay: shadow 0 (released at once); live the retry doubled per earlier check, at most ~6 h."""
    return 0 if mode != "live" else min(LIVE_RETRY_MAX, cfg.retry_s * (2 ** min(prior, 10)))


def busy_of(h: dict):
    """hz1's busy share from GET /v1/health (unsigned liveness: {ok, queued, running, workers, version}): (percent or
    None, text for the log). Logged only; sizing comes from the signed /v1/capacity (room_of)."""
    b = h.get("body") if isinstance(h, dict) else None
    if h.get("status") != 200 or not isinstance(b, dict):
        return None, f"hz1 health: HTTP {h.get('status')}"
    run, wk, q = b.get("running"), b.get("workers"), b.get("queued")
    if isinstance(run, int) and isinstance(wk, int) and wk > 0:
        pct = round(100 * run / wk)
        return pct, f"hz1 busy {pct}% (running {run}/{wk}, queued {q if isinstance(q, int) else '?'})"
    return None, "hz1 health: no running/workers"


def _whole(v):
    return int(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and v >= 0 else None


def room_of(cap: dict, cfg) -> int:
    """The claim size from the SIGNED GET /v1/capacity (Julian Q6): its top-level room (limit_queued_all - queued_all),
    with the calling key's own room (key.room) as an extra cap, then min(200, ACCEPT_LANE_MAX_FILES). -1: no answer or
    no room figure (nothing claimed). /v1/health is unsigned liveness only: never used for sizing."""
    b = cap.get("body") if isinstance(cap, dict) else None
    if cap.get("status") != 200 or not isinstance(b, dict) or _whole(b.get("room")) is None:
        return -1
    room = _whole(b["room"])
    k = b.get("key")
    kr = _whole(k.get("room")) if isinstance(k, dict) else None
    if kr is not None:
        room = min(room, kr)
    return max(0, min(room, cfg.max_files, 200))


SYNC_FAULT = "GitHub compare unavailable"


def sync_fault(res: dict) -> bool:
    """hz1 could not sync to the oma_commit sent (Julian Q3: a newer main makes hz1 sync; on a GitHub error it answers
    a fast fault "GitHub compare unavailable"): only a result with verdict "fault" (a rejection stays a rejection); never
    a verdict, a plain retry, not counted as a check, but counted per receipt (ACCEPT_LANE_MAX_SYNC_FAULTS, then
    laneSkip) and the lane backs off (sync_backoff)."""
    return res.get("verdict") == "fault" and any(isinstance(res.get(k), str) and SYNC_FAULT.lower() in res[k].lower()
                                                   for k in ("reason", "error", "fault"))


SYNC = {"n": {}, "wait": {}, "lock": threading.Lock()}   # (per slot: slot -> batches in a row with sync faults; its wait)


def sync_backoff(cfg, had: bool, slot: int = 1) -> int:
    """A slot's wait after a batch: 0 when it had no sync fault (and that slot's count starts over); else
    ACCEPT_LANE_SYNC_BACKOFF doubling per batch in a row with sync faults on that slot, at most ACCEPT_LANE_SYNC_BACKOFF_MAX
    (60 s .. 15 min): a compare outage must not have the lane sweep the queue. Per slot: another slot's clean batch never
    resets it (one shared count was reset by any clean batch, so with 2 slots an outage was only throttled)."""
    with SYNC["lock"]:
        if not had:
            SYNC["n"][slot] = 0
            SYNC["wait"][slot] = 0
            return 0
        SYNC["n"][slot] = SYNC["n"].get(slot, 0) + 1
        SYNC["wait"][slot] = min(cfg.sync_backoff_max, cfg.sync_backoff * (2 ** min(SYNC["n"][slot] - 1, 20)))
        return SYNC["wait"][slot]


def sync_wait(cfg, slot: int) -> int:
    """The back-off a slot set after its own last batch with results (ACCEPT_LANE_SYNC_BACKOFF before any)."""
    with SYNC["lock"]:
        return SYNC["wait"].get(slot, cfg.sync_backoff)


def classify(res: dict):
    """A server result that is not an accept: (outcome kind, flags) for the give-back. Never read for the log."""
    v = res.get("verdict")
    if sync_fault(res):
        return "the checking server could not sync main (GitHub compare unavailable)", {}
    if v == "rejected":
        return "rejected", {}
    if res.get("timed_out") and res.get("timeout_phase") == "lean" and isinstance(res.get("timeout_s"), int) and res["timeout_s"] >= 1500:
        return "lean timeout", {"slow": True}
    checks = res.get("checks") if isinstance(res.get("checks"), list) else []
    reason = res.get("reason") if isinstance(res.get("reason"), str) else ""
    if v == "fault" and "compile" in checks and not reason.startswith(("server: ", "leanfast: ")):
        return "ran without a verdict", {"runnerFault": True}
    return "not checked (the server's doing)", {}


def run_claim(cfg, site: Site, slot: int, stats: dict) -> str:
    """One cycle; returns "idle", "busy" (worked), "shadow" (a sample taken: wait the shadow interval), "error"."""
    h = LF.call("GET", "/v1/health", timeout=30)
    pct, txt = busy_of(h)
    stats["busy_pct"] = pct
    log(f"slot {slot}: {txt}")
    with CLAIM_LOCK:
        cap = LF.call("GET", "/v1/capacity", timeout=30)
        n = room_of(cap, cfg)
        if n < 0:
            log(f"slot {slot}: capacity: HTTP {cap.get('status')}: nothing claimed")
            return "error"
        if n == 0:
            log(f"slot {slot}: no room on the checking server: nothing claimed")
            return "idle"
        free = None
        if cfg.idle_only:   # (ACCEPT_LANE_IDLE_ONLY: hz1's own queue keeps priority; the lane fills idle slots only)
            cb = cap.get("body") if isinstance(cap.get("body"), dict) else {}
            qa, free = _whole(cb.get("queued_all")), _whole(cb.get("free_slots"))
            if qa is None or free is None or qa > 0 or free == 0:
                log(f"slot {slot}: hz1 has a queue, skipping claim (queued {qa if qa is not None else '?'}, "
                    f"free slots {free if free is not None else '?'})")
                return "shadow" if stats.get("mode") == "shadow" else "idle"
        st, ms = site.post({"action": "main_state"})
        commit = (ms or {}).get("state", {}).get("commit") if isinstance(ms, dict) else None
        if st != 200 or not isinstance(commit, str) or not HEX40.match(commit):
            log(f"slot {slot}: the site's index of main: HTTP {st}, no commit: nothing claimed")
            return "error"
        mode = "live" if ms.get("acceptMode") == "live" else "shadow"   # (anything else: shadow, the smaller)
        if stats.get("mode") != mode:
            log(f"slot {slot}: the site's accept mode: {mode}")
            stats["mode"] = mode
        if mode == "shadow":
            if slot > 1:
                return "idle"   # (shadow: one sample at a time)
            n = min(n, cfg.shadow_files, free if free is not None else n)
        # (the site's claim-time form c<14 digits>, so holdBlocked applies; "hzl" + hex: never a GitHub lane's id)
        claim = "c" + time.strftime("%Y%m%d%H%M%S", time.gmtime()) + "hzl" + secrets.token_hex(4)
        st, ans = site.post({"action": "claim", "claim": claim, "n": n})
    files = (ans or {}).get("files") if isinstance(ans, dict) else None
    if st != 200 or not isinstance(files, list):
        log(f"slot {slot}: claim {claim}: HTTP {st}: nothing claimed")
        return "error"
    if not files:
        log(f"slot {slot}: claim {claim}: empty ({safe((ans or {}).get('claimState', '?'), 40)})")
        return "idle"
    log(f"slot {slot}: claim {claim} ({mode}): {len(files)} files (receipts {safe(files[0].get('seq'), 12)}..{safe(files[-1].get('seq'), 12)}), oma_commit {safe(commit, 12)}")
    r = check_claim(cfg, site, slot, claim, commit, files, stats, mode)
    return "shadow" if mode == "shadow" and r not in ("error", "sync") else r


def check_claim(cfg, site, slot, claim, commit, files, stats, mode="shadow") -> str:
    limit = cfg.max_checks if mode == "live" else cfg.shadow_max_checks
    prior = {}        # seq -> the lane's earlier checks of it (the bound, and live's growing retryAt)
    def rs(q):
        return retry_for(cfg, mode, prior.get(q, 0))
    out = {}          # seq -> report row (a give-back or a rejection); absent and not credited at the end: given back
    done_with = set() # seqs the lane is done with (the bound reached): given back with laneSkip
    credited = set()
    rows = {}         # seq -> {path, sha, blob, bytes (in memory), order}
    held = [f.get("seq") for f in files if isinstance(f.get("seq"), int)]
    bid, done_batch = None, False
    try:
        paths = {f.get("path") for f in files}
        for f in files:
            seq, path = f.get("seq"), f.get("path")
            if not isinstance(seq, int) or not isinstance(path, str):
                continue
            prior[seq] = cfg.checks.count(seq, mode)
            if prior[seq] >= limit:   # (never sent to hz1 again: marked for the other lanes)
                out[seq] = skip(defer(seq, f"checked {prior[seq]} times by the accept lane: left to the other lanes", 0), mode == "live")
                done_with.add(seq)
                continue
            if cfg.syncs.count(seq, mode) >= cfg.max_syncs:   # (hz1 could not sync main for it that often: to the other lanes)
                out[seq] = skip(defer(seq, f"the checking server could not sync main {cfg.syncs.count(seq, mode)} times: left to the other lanes", 0), mode == "live")
                done_with.add(seq)
                continue
            try:
                data = f.get("content").encode("utf-8")
            except (AttributeError, UnicodeEncodeError):
                out[seq] = defer(seq, "the content could not be read as UTF-8 here", rs(seq))
                continue
            b = git_blob(data)
            if b != f.get("gitBlob"):
                out[seq] = defer(seq, "the content does not match its receipt's git blob here", rs(seq))
                continue
            pre = prerequisite_of(path)
            if pre and pre in paths:
                out[seq] = defer(seq, f"its prerequisite {pre} is in this claim", rs(seq))
                continue
            try:   # (the server's order key: receipt time in ms, as site_batch_remote.sh)
                ra = str(f.get("receivedAt", ""))
                frac = re.match(r"^.{19}\.([0-9]{1,3})", ra)
                ms = calendar.timegm(time.strptime(ra[:19], "%Y-%m-%dT%H:%M:%S")) * 1000 + (int(frac.group(1).ljust(3, "0")) if frac else 0)
            except ValueError:
                ms = int(time.time() * 1000)
            # (order: receipt ms * 1000 + the file's place in the claim; seq is opaque, no arithmetic on it: Q8)
            rows[seq] = {"path": path, "sha": hashlib.sha256(data).hexdigest(), "blob": b, "data": data, "order": ms * 1000 + len(rows) % 1000}
        if not rows:
            return "busy"
        by_id = {}
        for s in rows:
            by_id[f"s{s}"] = s
        payload = {"files": [{"id": i, "path": rows[s]["path"], "order": rows[s]["order"], "content": rows[s]["data"].decode("utf-8")} for i, s in by_id.items()],
                   "oma_commit": commit, "client_batch_id": f"{claim}-p1", "try_timeout_s": cfg.try_timeout, "lease_s": cfg.lease}
        ans = {"status": 0}
        for t in range(3):   # (the same client_batch_id: a retried POST never queues twice)
            ans = LF.call("POST", "/v1/batches", payload, timeout=120)
            if ans.get("status") in (200, 202) and isinstance((ans.get("body") or {}).get("batch_id"), str):
                break
            if ans.get("status") not in (0, 429) and ans.get("status", 0) < 500 or STOP.is_set():
                break
            STOP.wait(min(60, ans.get("retry_after") or 5 * (t + 1)))
        payload = None
        for r in rows.values():
            r["data"] = None   # (the bytes are not kept past the POST)
        bid = (ans.get("body") or {}).get("batch_id") if ans.get("status") in (200, 202) else None
        if isinstance(bid, str):
            cfg.checks.add(list(rows), mode)   # (hz1's time is spent on them: counted for the bound, in this mode)
            done_with.update(q for q in rows if prior.get(q, 0) + 1 >= limit)
        if not isinstance(bid, str):
            log(f"slot {slot}: claim {claim}: the checking server took no batch (HTTP {ans.get('status')}): {len(rows)} files given back")
            for s in rows:
                out[s] = defer(s, "the checking server took no batch", rs(s))
            return "error"
        results, after = {}, 0
        start = last_renew = last_lease = time.time()
        while len(results) < len(rows) and not STOP.is_set():
            now = time.time()
            if now - start > cfg.wait_max:
                break
            if now - last_renew >= cfg.renew_s:
                st, rn = site.post({"action": "renew", "claim": claim}, timeout=30)
                last_renew = now
                if st == 200 and isinstance((rn or {}).get("held"), list):
                    held = [s for s in rn["held"] if isinstance(s, int)]
            if now - last_lease >= cfg.lease / 3:
                LF.call("POST", f"/v1/batches/{urllib.parse.quote(bid, safe='')}/renew", {}, timeout=10)
                last_lease = now
            ev = LF.call("GET", f"/v1/batches/{urllib.parse.quote(bid, safe='')}/events?after={after}&wait=20", timeout=30)
            body = ev.get("body") if isinstance(ev.get("body"), dict) else {}
            if ev.get("status") != 200:
                STOP.wait(5)
                continue
            for e in body.get("events") or []:
                r = LF._result(e) if isinstance(e, dict) else None
                sid = r.get("id") if r else None
                if isinstance(sid, str) and sid in by_id:   # (the id looked up as sent, never parsed: Q8)
                    results[by_id[sid]] = r
            # (hz1's seq: unique and strictly increasing, a cursor only: never moved back, never read as a count)
            after = max(after, body["next_after"]) if isinstance(body.get("next_after"), int) and not isinstance(body.get("next_after"), bool) else after
            if body.get("batch_done") and len(results) < len(rows):
                break
        done_batch = len(results) == len(rows)
        synced = [s for s, res in results.items() if sync_fault(res)]
        if synced:   # (hz1 could not sync main: no check ran, so none counted for the bound; a plain retry, capped)
            cfg.checks.add(synced, mode, -1)
            cfg.syncs.add(synced, mode)
            done_with.difference_update(synced)
            done_with.update(q for q in synced if cfg.syncs.count(q, mode) >= cfg.max_syncs)
            log(f"slot {slot}: claim {claim}: {len(synced)} files: the checking server could not sync main (GitHub compare unavailable): given back")
        had_sync = bool(synced)
        # verify, then accept
        now = time.time()
        sendable, refused = [], {}
        for s, r in rows.items():
            res = results.get(s)
            if res is None:
                out[s] = defer(s, "no verdict from the checking server in time" if not STOP.is_set() else "stopped", rs(s))
                continue
            if res.get("verdict") == "accepted":
                ok, why, rec = verify_receipt(res.get("receipt"), cfg.keys, s, r["path"], r["sha"], r["blob"], now, claim=claim)
                if not ok:
                    refused[why] = refused.get(why, 0) + 1
                    out[s] = defer(s, f"receipt refused here ({why})", rs(s))
                    continue
                sendable.append({"seq": s, "path": r["path"], "sha256": r["sha"], "gitBlob": r["blob"], "envCommit": rec.get("env_commit"),
                                 "snapshotCommit": rec.get("snapshot_commit"), "ltsCheckCommit": rec.get("lts_check_commit"),
                                 "toolchain": rec.get("toolchain"), "prereqs": rec.get("prereqs"), "verdict": "accepted",
                                 "bytes": rec.get("bytes"), "jobId": rec.get("job_id"), "attempt": rec.get("attempt"),
                                 "failedCheck": rec.get("failed_check"), "receipt": res.get("receipt")})
                continue
            kind, flags = classify(res)
            reason = res.get("reason") if isinstance(res.get("reason"), str) else ""
            if kind == "rejected" and mode == "live" and cfg.reject == "auto":
                ok, why, _ = verify_receipt(res.get("receipt"), cfg.keys, s, r["path"], r["sha"], r["blob"], now, verdict="rejected", claim=claim)
                if ok and reason.strip():
                    # (with its receipt: the site verifies the signature itself before it takes a rejection)
                    out[s] = {"seq": s, "outcome": "rejected", "reason": ("checking server: " + reason.strip())[:300], "receipt": res.get("receipt")}
                    continue
            out[s] = defer(s, f"{kind}: {reason.strip()[:200]}" if reason.strip() else kind, rs(s), **flags)
        if refused:
            log(f"slot {slot}: claim {claim}: receipts refused here: {json.dumps(refused, sort_keys=True)}")
        if sendable and not STOP.is_set():
            # (in chunks: the site reads a body of 512 KB at most; one 413 would defer every file)
            chunks, cur, size = [], [], 64
            for f in sendable:
                b = len(json.dumps(f, separators=(",", ":"))) + 1
                if cur and (size + b > cfg.accept_chunk or len(cur) >= 100):
                    chunks.append(cur)
                    cur, size = [], 64
                cur.append(f)
                size += b
            if cur:
                chunks.append(cur)
            would, shadow, codes = 0, False, []
            for part in chunks:
                if STOP.is_set():
                    for f in part:
                        out[f["seq"]] = defer(f["seq"], "stopped", rs(f["seq"]))
                    continue
                st, ans = site.post({"action": "accept", "claim": claim, "files": part}, timeout=60)
                codes.append(st)
                shadow = shadow or (isinstance(ans, dict) and ans.get("shadow") is True)
                got = {x.get("seq"): x for x in (ans or {}).get("results", []) if isinstance(x, dict)} if st == 200 else {}
                for f in part:
                    x = got.get(f["seq"])
                    if x and x.get("wouldCredit") is True:
                        would += 1
                    if x and x.get("credited") is True:
                        credited.add(f["seq"])
                    else:
                        why = ",".join(x.get("refuse") or [])[:150] if x else f"HTTP {st}"
                        out[f["seq"]] = defer(f["seq"], ("shadow: not credited at acceptance" if shadow else "not credited at acceptance")
                                              + (f" ({why})" if why else ""), rs(f["seq"]))
            stats["would_accept"] = stats.get("would_accept", 0) + would
            log(f"slot {slot}: claim {claim}: accept in {len(chunks)} call(s) (HTTP {','.join(map(str, sorted(set(codes))))}): "
                f"{len(credited)} of {len(sendable)} credited, {would} would credit" + (" (shadow)" if shadow else ""))
        elif sendable:
            for f in sendable:
                out[f["seq"]] = defer(f["seq"], "stopped", rs(f["seq"]))
        if results:   # (this slot's back-off only)
            sync_backoff(cfg, had_sync, slot)
        return "sync" if had_sync else "busy"
    except SiteKilled as e:
        log(f"slot {slot}: claim {claim}: the site's kill switch ({e}): giving back and stopping")
        STOP.set()
        raise
    finally:
        rows = None
        try:   # (the give-back first: it is what the stop budget is for; then the server batch)
            for q in done_with:
                if q in out and out[q]["outcome"] == "defer" and not out[q].get("laneSkip"):
                    out[q] = skip(out[q], mode == "live")
            give_back(cfg, site, slot, claim, files, held, out, credited, stats, mode)
        finally:
            if bid and not done_batch:
                for _ in range(3):
                    c = LF.call("DELETE", f"/v1/batches/{urllib.parse.quote(bid, safe='')}", timeout=10)
                    if c.get("status") in (200, 202, 204, 404) or (STOP.is_set() and stop_left() <= 2):
                        break


def reshape(rows, step, mode, cfg):
    """A report the site refused for its mode (it changed since main_state, or the accept went off mid-claim): step 1,
    rejections given back instead; step 2, every row in the other mode's form (shadow and off: released at once)."""
    other = "shadow" if mode == "live" else "live"
    out = []
    for r in rows:
        why = r.get("reason", "")
        why = why[len("accept lane: "):] if why.startswith("accept lane: ") else why
        if r.get("laneSkip"):
            out.append(skip(r))   # (released at once with its mark: taken in every mode; never slow/runnerFault)
        elif r["outcome"] == "rejected":
            out.append(defer(r["seq"], "rejected by the checking server (not reported now): " + why, retry_for(cfg, mode if step == 1 else other)))
        elif step == 2:
            out.append(defer(r["seq"], why, retry_for(cfg, other), **{k: True for k in ("slow", "runnerFault") if r.get(k)}))
        else:
            out.append(r)
    return out


def report_chunks(rows, max_bytes):
    """The report's rows in parts of at most 200 rows and max_bytes of JSON (ACCEPT_LANE_ACCEPT_CHUNK_BYTES, as the accept
    calls): a rejection carries its signed receipt, so 200 of them could pass the site's 512 KB body cap (a 413)."""
    parts, cur, size = [], [], 128
    for r in rows:
        b = len(json.dumps(r, separators=(",", ":"))) + 1 + 40   # (+ its retryAt once timed)
        if cur and (size + b > max_bytes or len(cur) >= 200):
            parts.append(cur)
            cur, size = [], 128
        cur.append(r)
        size += b
    if cur:
        parts.append(cur)
    return parts


def give_back(cfg, site, slot, claim, files, held, out, credited, stats, mode="shadow"):
    rows = []
    for f in files:
        s = f.get("seq")
        if not isinstance(s, int) or s in credited:
            continue
        rows.append(out.get(s) or defer(s, "stopped" if STOP.is_set() else "not decided", retry_for(cfg, mode)))
    rej = given = 0
    for part in report_chunks(rows, cfg.accept_chunk):
        st, ans = 0, None
        for step in (0, 1, 2):
            try:
                st, ans = site.post({"action": "report", "claim": claim, "results": timed(part)}, timeout=60, must=True)
            except SiteKilled as e:   # (an older site; this one keeps report open: the lease returns them)
                log(f"slot {slot}: claim {claim}: report refused ({e}): {len(part)} files return when the claim's lease ends")
            except SiteRefused as e:
                if e.error == "lane_outcome_refused" and step < 2:
                    log(f"slot {slot}: claim {claim}: report refused for the {mode} mode: sent again "
                        + ("without rejections" if step == 0 else "in the other mode's form"))
                    part = reshape(part, step + 1, mode, cfg)
                    continue
                st = e.status
                log(f"slot {slot}: claim {claim}: report refused ({e}): {len(part)} files return when the claim's lease ends")
                if e.error != "lane_outcome_refused":
                    raise
            break
        okn = sum(1 for x in (ans or {}).get("results", []) if isinstance(x, dict) and x.get("ok") is True) if st == 200 else 0
        if okn < len(part):
            log(f"slot {slot}: claim {claim}: report HTTP {st}: {okn} of {len(part)} recorded (the rest return when the lease ends)")
        k = sum(1 for r in part if r["outcome"] == "rejected")
        stats["skipped"] = stats.get("skipped", 0) + sum(1 for r in part if r.get("laneSkip"))
        rej, given = rej + k, given + len(part) - k
    stats["credited"] += len(credited)
    stats["given_back"] += given
    stats["rejected"] += rej
    log(f"slot {slot}: claim {claim}: done: {len(credited)} credited, {given} given back"
        + (" (released at once)" if mode != "live" else "") + f", {rej} rejected")
    write_status(cfg, stats)


def write_status(cfg, stats):
    if not cfg.status_file:
        return
    try:
        tmp = cfg.status_file + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump({**stats, "at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}, f)
        os.replace(tmp, cfg.status_file)
    except OSError:
        pass


def slot_loop(cfg, site, slot, stats):
    while not STOP.is_set():
        try:
            r = run_claim(cfg, site, slot, stats)
        except SiteKilled as e:
            log(f"slot {slot}: the site's kill switch ({e}): stopping")
            stop_left()
            STOP.set()
            return
        except SiteRefused as e:
            code = 2 if e.status == 401 else 3
            log(f"slot {slot}: the site refused the lane (HTTP {int(e.status)} {safe(e.error, 40)}): stopping (exit {code})")
            EXIT["code"] = code
            STOP.set()
            return
        except Exception as e:   # (never a file's text: the exception's type only)
            log(f"slot {slot}: error {type(e).__name__}: backing off")
            r = "error"
        w = {"idle": cfg.idle_s, "error": cfg.error_s, "shadow": cfg.shadow_interval}.get(r, 0)
        if r == "sync":   # (sync faults: this slot backs off, doubling; in shadow never sooner than the sample interval)
            w = max(sync_wait(cfg, slot), cfg.shadow_interval if stats.get("mode") == "shadow" else 0)
            log(f"slot {slot}: the checking server could not sync main: backing off {w} s")
        if cfg.once:
            STOP.set()
            return
        STOP.wait(w)


def config() -> "Cfg | None":
    c = Cfg()
    e = os.environ
    allow_http = e.get("ACCEPT_LANE_ALLOW_HTTP") == "1"
    c.site = e.get("ACCEPT_LANE_SITE", "").strip()
    c.site_key = e.get("ACCEPT_LANE_SITE_KEY_FILE", "/etc/lts/site-lane.key").strip()
    lf = e.get("LEANFAST_URL", "").strip()
    errs = []
    for name, u in (("ACCEPT_LANE_SITE", c.site), ("LEANFAST_URL", lf)):
        p = urllib.parse.urlsplit(u)
        if not (p.scheme == "https" or (allow_http and p.scheme == "http")) or not p.hostname:
            errs.append(f"{name} must be an https URL")
        elif not allow_http and (p.hostname in ("localhost",) or p.hostname.startswith("127.") or p.hostname in ("::1", "0.0.0.0")):
            errs.append(f"{name} must not be a loopback address (the lane reaches the checker through its public gateway)")
    if e.get("LEANFAST_SECRET"):
        errs.append("LEANFAST_SECRET must not be set: the gateway key is read from LEANFAST_SECRET_FILE")
    os.environ.setdefault("LEANFAST_KEY_ID", GATEWAY_KEY_NAME)
    os.environ.setdefault("LEANFAST_SECRET_FILE", f"/etc/lts/{GATEWAY_KEY_NAME}.key")
    if not KEY_ID_RE.match(e.get("LEANFAST_KEY_ID", "").strip()):
        errs.append("LEANFAST_KEY_ID is not a key name")
    if not LF._secret_file():
        errs.append("the gateway key file (LEANFAST_SECRET_FILE) cannot be read")
    try:
        with open(c.site_key, encoding="utf-8") as f:
            if len(f.read().strip()) < 32:
                errs.append("the site key file holds no token (32 characters at least)")
    except OSError:
        errs.append("the site key file (ACCEPT_LANE_SITE_KEY_FILE) cannot be read")
    c.keys = parse_receipt_keys(e.get("ACCEPT_LANE_RECEIPT_KEYS", "{}"), allow_test=e.get("ACCEPT_LANE_ALLOW_TEST_KEYS") == "1")
    if not c.keys:
        errs.append("ACCEPT_LANE_RECEIPT_KEYS pins no usable key")
    c.reject = e.get("ACCEPT_LANE_REJECT", "auto").strip()
    if c.reject not in ("auto", "defer"):
        errs.append("ACCEPT_LANE_REJECT: auto (reported in live) or defer")
    c.max_files = num("ACCEPT_LANE_MAX_FILES", 200, 1, 200)
    # one claim in flight, whatever ACCEPT_LANE_INFLIGHT says (Julian's box review of 310860f: clamped in code for now)
    c.inflight = 1
    if os.environ.get("ACCEPT_LANE_INFLIGHT", "1").strip() not in ("", "1"):
        log("ACCEPT_LANE_INFLIGHT ignored: one claim in flight")
    c.idle_s = num("ACCEPT_LANE_IDLE_SECONDS", 60, 1, 3600)
    c.error_s = num("ACCEPT_LANE_ERROR_SECONDS", 300, 1, 3600)
    c.wait_max = num("ACCEPT_LANE_WAIT_MAX", 2400, 1, 3000)
    c.try_timeout = num("ACCEPT_LANE_TRY_TIMEOUT", 1800, 60, 3600)
    c.lease = num("ACCEPT_LANE_LEASE", 900, 60, 7200)
    c.renew_s = num("ACCEPT_LANE_RENEW_SECONDS", 600, 1, 1800)
    c.retry_s = num("ACCEPT_LANE_RETRY_SECONDS", 900, 120, 3600)   # (live; the site: more than 60 s, at most 6 h)
    c.shadow_files = num("ACCEPT_LANE_SHADOW_FILES", 10, 1, 20)
    c.shadow_interval = num("ACCEPT_LANE_SHADOW_INTERVAL", 600, 60, 86400)
    c.idle_only = num("ACCEPT_LANE_IDLE_ONLY", 1, 0, 1) == 1   # (1: claim only while hz1 has no queue and free slots)
    c.max_checks = num("ACCEPT_LANE_MAX_CHECKS", 3, 1, 10)
    c.shadow_max_checks = num("ACCEPT_LANE_SHADOW_MAX_CHECKS", 1, 1, 3)
    c.accept_chunk = num("ACCEPT_LANE_ACCEPT_CHUNK_BYTES", 262144, 4096, 450000)
    STOP_AT["budget"] = num("ACCEPT_LANE_STOP_BUDGET", 90, 10, 600)
    sd = e.get("ACCEPT_LANE_STATE_DIR", e.get("STATE_DIRECTORY", "").split(":")[0]).strip()
    if sd and not os.path.isdir(sd):
        errs.append("ACCEPT_LANE_STATE_DIR is not a directory")
    c.checks = Checks(sd if sd and os.path.isdir(sd) else "")   # (per mode, as syncs)
    c.syncs = Checks(sd if sd and os.path.isdir(sd) else "", "syncs.json")   # (hz1's sync faults per receipt and mode: the cap)
    c.max_syncs = num("ACCEPT_LANE_MAX_SYNC_FAULTS", 3, 1, 20)
    c.sync_backoff = num("ACCEPT_LANE_SYNC_BACKOFF", 60, 1, 3600)
    c.sync_backoff_max = num("ACCEPT_LANE_SYNC_BACKOFF_MAX", 900, 1, 21600)
    c.status_file = e.get("ACCEPT_LANE_STATUS_FILE", "").strip()
    c.once = e.get("ACCEPT_LANE_ONCE") == "1"
    if errs:
        for x in errs:
            log("config: " + x)
        return None
    return c


def main() -> int:
    if os.environ.get("ACCEPT_LANE_ENABLED") != "1":
        log("off (ACCEPT_LANE_ENABLED is not 1): nothing claimed")
        return 0
    cfg = config()
    if cfg is None:
        return 2
    def on_stop(*_):
        stop_left()   # (the stop budget starts now)
        STOP.set()
    for s in (signal.SIGTERM, signal.SIGINT):
        signal.signal(s, on_stop)
    stats = {"credited": 0, "given_back": 0, "rejected": 0, "would_accept": 0, "site_429": 0, "busy_pct": None, "mode": None}
    site = Site(cfg.site, cfg.site_key, stats)
    log(f"on: live {cfg.inflight} claim(s) of at most {cfg.max_files} files; shadow {cfg.shadow_files} files every "
        f"{cfg.shadow_interval} s; {len(cfg.keys)} pinned receipt key(s); rejections {cfg.reject}; checks state "
        + ("kept" if cfg.checks.path else "in memory"))
    threads = [threading.Thread(target=slot_loop, args=(cfg, site, k + 1, stats), daemon=True) for k in range(cfg.inflight)]
    for t in threads:
        t.start()
        if cfg.inflight > 1:
            STOP.wait(5)   # (staggered: the second claim sees the room the first left)
    while any(t.is_alive() for t in threads):
        for t in threads:
            t.join(timeout=1)
    log(f"stopped: {stats['credited']} credited, {stats['given_back']} given back, {stats['rejected']} rejected, {stats['site_429']} site 429s")
    return EXIT["code"]


if __name__ == "__main__":
    sys.exit(main())
