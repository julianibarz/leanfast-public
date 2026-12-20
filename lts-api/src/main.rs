//! lts-api: the HTTPS-facing checking API for lefttosolve.com.
//!
//! Batches of Lean files come in, each file becomes an independent job, a pool of workers runs one external check
//! command per job (on the VM: the site's own tools/batch_check.sh path, sandboxed), and results go out as events that
//! the caller can read (long-poll) or receive as signed webhooks. Every request is HMAC-signed with a shared secret.
//!
//! State lives in one SQLite file, so a restart loses nothing: running jobs go back to the queue (their old check is
//! stopped first with LTS_KILL; `attempts` counts the tries and each result names its `attempt`). A try's result, its
//! event, a first_ok win and the batch's end are recorded in one transaction.
//!
//! Admission is bounded: a batch that would put more than LTS_MAX_QUEUED_ALL jobs in the queue (all keys) is refused
//! with 429, a Retry-After header and {error, queued_all, limit, retry_after_s}; a repeated client_batch_id still
//! answers 200. A batch with `lease_s` must be touched by its owner (GET it, GET its events, GET /v1/events, or POST
//! .../renew) at least every lease_s seconds; otherwise its queued jobs are cancelled ("lease expired"; checked every
//! 15 s) while running ones finish.
//!
//! The queue is strictly ordered: workers always take the queued job with the smallest order key (`files[].order`,
//! else the batch's `order`, else its arrival time in ms * 1000), across all batches and keys. Each try is capped by
//! the batch's `try_timeout_s`; a try over its cap ends as a fault with `timed_out: true`, so the caller can requeue.
//!
//! Routes (all /v1 routes but /v1/health are HMAC-signed):
//!   POST   /v1/batches               {files: [{path, content, id?, order?}], oma_commit?, callback_url?, mode?,
//!                                     order?, try_timeout_s?, client_batch_id?, lease_s?}  -> 202 {batch_id, jobs}
//!                                     (a repeated client_batch_id -> 200 {batch_id, jobs, duplicate: true})
//!                                     (queue full -> 429 + Retry-After)
//!   GET    /v1/batches/{id}          batch with its jobs (touches its lease)
//!   DELETE /v1/batches/{id}          cancel its queued and running jobs
//!   GET    /v1/batches/{id}/events   ?after=N&wait=S long-poll of one batch's events (touches its lease)
//!   POST   /v1/batches/{id}/renew    touch the lease -> {batch_id, lease_until} (unix s; null without a lease)
//!   GET    /v1/events                ?after=N&wait=S long-poll of the events of all batches of the calling key
//!                                     (touches the lease of every open batch of the key)
//!   GET    /v1/jobs/{id}             one job
//!   DELETE /v1/jobs/{id}             cancel one job (queued or running)
//!   POST   /v1/check                 one file, waits up to wait_s for its verdict
//!   GET    /v1/capacity              workers, running, queued, queued_all, limit_queued_all, room, free slots,
//!                                     recent try durations
//!   GET    /v1/health, /healthz      unsigned
//!
//! Env:
//!   LTS_LISTEN       127.0.0.1:8080 (TLS is terminated in front, by Caddy)
//!   LTS_DATA         data dir (db, job work dirs)                       default ./data
//!   LTS_KEYS         JSON file {"<key id>": "<hex secret>", ...}         default $LTS_DATA/keys.json
//!   LTS_CHECK        check command, called as `<cmd> '<meta json {job_id, path, oma_commit, timeout_s}>'` with the
//!                    file on stdin; the last stdout line must be the verdict JSON ({"verdict": ..., "reason": ...});
//!                    at most 4 MiB of its stdout and of its stderr are kept
//!   LTS_KILL         optional stop command, called as `<cmd> <job id>` on timeout, cancel, and at startup for jobs
//!                    left running
//!   LTS_WORKERS      parallel checks                                     default 4
//!   LTS_TIMEOUT_S    hard limit per job                                  default 3600
//!   LTS_TRY_TIMEOUT_S  default per-try limit (a batch may set try_timeout_s, 60..=3600); never above LTS_TIMEOUT_S
//!                    default 1800
//!   LTS_MAX_QUEUED   queued+running jobs allowed per key                 default 20000
//!   LTS_MAX_QUEUED_ALL  queued jobs allowed across all keys (admission)  default 120
//! Limits: 500 files per batch, 2 MiB per file, 64 MiB per request body.

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, oneshot};

type HmacSha256 = Hmac<Sha256>;

const MAX_FILES: usize = 500;
const MAX_OPEN_BYTES: i64 = 2 << 30;
/// per file (the site accepts up to 1,900,000 bytes)
const MAX_FILE_BYTES: usize = 2 << 20;
/// per request body, before and after authentication (a JSON-escaped batch of several full-size files fits)
const MAX_BODY_BYTES: usize = 64 << 20;
const SKEW_S: i64 = 300;
const KEEP_DAYS: i64 = 7;
const CALLBACK_GIVE_UP_S: i64 = 24 * 3600;
const LOG_KEEP: usize = 20_000;

fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}
fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", hex::encode(rand::random::<[u8; 12]>()))
}
fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}
pub fn sign(secret: &[u8], ts: &str, method: &str, path: &str, body: &[u8]) -> String {
    let mut m = HmacSha256::new_from_slice(secret).unwrap();
    m.update(format!("{ts}.{method}.{path}.{}", sha256_hex(body)).as_bytes());
    hex::encode(m.finalize().into_bytes())
}

// ---------- verdict receipts ----------
struct ReceiptSigner {
    key: SigningKey,
    key_id: String,
    public_keys: Vec<Value>,
}

fn receipt_key_path(mut env: impl FnMut(&str) -> Option<String>) -> Option<PathBuf> {
    env("LTS_RECEIPT_KEY_FILE").map(PathBuf::from)
        .or_else(|| env("CREDENTIALS_DIRECTORY").map(|d| PathBuf::from(d).join("verdict-key")))
}

impl ReceiptSigner {
    // Bad or unavailable credentials disable receipts, never the gateway. Errors contain no key material.
    fn load(path: Option<&std::path::Path>, old: &str) -> Option<Arc<Self>> {
        let Some(path) = path else {
            eprintln!("receipts: off (no key)");
            return None;
        };
        // The seed stays in this process: no core dump (incl. piped core handlers) and no same-user ptrace/proc reads.
        // Fail closed: if the kernel refuses, receipts stay off.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            eprintln!("receipts: off (cannot disable core dumps)");
            return None;
        }
        let mut seed = match std::fs::read(path) {
            Ok(seed) => seed,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    eprintln!("receipts: off (no key)");
                } else {
                    eprintln!("receipts: off (cannot read key)");
                }
                return None;
            }
        };
        let key = match <&[u8; 32]>::try_from(seed.as_slice()) {
            Ok(bytes) => SigningKey::from_bytes(bytes),
            Err(_) => {
                seed.fill(0);
                eprintln!("receipts: off (key must be exactly 32 bytes)");
                return None;
            }
        };
        seed.fill(0);
        let public = key.verifying_key().to_bytes();
        let key_id = sha256_hex(&public)[..16].to_owned();
        let mut public_keys = vec![json!({"key_id": key_id, "pub_b64": B64.encode(public)})];
        let mut seen = HashSet::from([key_id.clone()]);
        for entry in old.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let valid = entry.split_once(':').and_then(|(id, b64)| {
                let bytes: [u8; 32] = B64.decode(b64.trim()).ok()?.try_into().ok()?;
                VerifyingKey::from_bytes(&bytes).ok()?;
                let id = id.trim();
                (id == &sha256_hex(&bytes)[..16]).then(|| (id.to_owned(), bytes))
            });
            match valid {
                Some((id, bytes)) => {
                    if seen.insert(id.clone()) {
                        public_keys.push(json!({"key_id": id, "pub_b64": B64.encode(bytes)}));
                    }
                }
                None => eprintln!("receipts: ignoring invalid old public key"),
            }
        }
        Some(Arc::new(Self { key, key_id, public_keys }))
    }

    fn public_json(&self) -> Value {
        json!({"alg": "ed25519", "current": self.key_id, "keys": self.public_keys})
    }
}

fn is_hex(v: &Value, len: usize) -> bool {
    v.as_str().is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

// No floating point anywhere in signed records (including future nested metadata).
fn receipt_integer_numbers(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_i64() || n.is_u64(),
        Value::Array(a) => a.iter().all(receipt_integer_numbers),
        Value::Object(o) => o.values().all(receipt_integer_numbers),
        _ => true,
    }
}

struct Cfg {
    data: PathBuf,
    check: Vec<String>,
    kill: Option<Vec<String>>,
    workers: usize,
    timeout: Duration,
    /// default per-try limit, already capped by `timeout`
    try_timeout: Duration,
    max_queued: i64,
    /// queued jobs allowed across all keys (admission limit)
    max_queued_all: i64,
    /// keys allowed to send `skip_checks` (shadow runs only; LTS_SHADOW_KEYS, comma-separated key ids)
    shadow_keys: HashSet<String>,
    /// per-key limits for a restricted key (LTS_KEY_LIMITS="<key>:<max open jobs>:<files per minute>,..."): fewer open
    /// (queued + running) jobs than LTS_MAX_QUEUED, and at most that many files submitted in any 60 s
    key_limits: HashMap<String, (i64, i64)>,
    /// read-only grants (LTS_READ_GRANTS="<reader>:<owner>+<owner>,..."): the reader may GET batches, their events and
    /// jobs of the named owners' batches by id; never submit, cancel, renew or list them, and its reads never touch a lease
    read_grants: HashMap<String, Vec<String>>,
    /// per-key cap on a try (LTS_KEY_MAX_TRY_S="<key>:<s>,..."): that key's batches never hold a worker longer
    key_max_try: HashMap<String, u64>,
    receipts: Option<Arc<ReceiptSigner>>,
    receipt_ttl_s: i64,
    receipt_keep_days: i64,
}

fn parse_key_max_try(s: &str) -> HashMap<String, u64> {
    let mut m = HashMap::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once(':').map(|(k, v)| (k.trim(), v.trim().parse::<u64>())) {
            Some((k, Ok(v))) if !k.is_empty() && v >= 60 => {
                m.insert(k.to_string(), v);
            }
            _ => eprintln!("LTS_KEY_MAX_TRY_S: ignoring {part:?}"),
        }
    }
    m
}

fn parse_read_grants(s: &str) -> HashMap<String, Vec<String>> {
    let mut m = HashMap::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((reader, owners)) = part.split_once(':') else {
            eprintln!("LTS_READ_GRANTS: ignoring {part:?}");
            continue;
        };
        let owners: Vec<String> = owners.split('+').map(str::trim).filter(|o| !o.is_empty()).map(String::from).collect();
        if reader.trim().is_empty() || owners.is_empty() {
            eprintln!("LTS_READ_GRANTS: ignoring {part:?}");
            continue;
        }
        m.insert(reader.trim().to_string(), owners);
    }
    m
}

fn parse_key_limits(s: &str) -> HashMap<String, (i64, i64)> {
    s.split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| {
            let p: Vec<&str> = e.split(':').collect();
            assert!(p.len() == 3, "LTS_KEY_LIMITS: <key>:<max open>:<files per minute>, got {e}");
            (p[0].to_owned(), (p[1].parse().expect("LTS_KEY_LIMITS max open"), p[2].parse().expect("LTS_KEY_LIMITS per minute")))
        })
        .collect()
}

struct App {
    cfg: Cfg,
    keys: HashMap<String, Vec<u8>>,
    db: Mutex<Connection>,
    queue_bell: Notify,
    event_bell: Notify,
    outbox_bell: Notify,
    seen_sigs: Mutex<(HashSet<String>, std::collections::VecDeque<(i64, String)>)>,
    cancels: Mutex<HashMap<String, oneshot::Sender<()>>>,
    http: reqwest::Client,
}

type Shared = Arc<App>;

// ---------- errors ----------
struct ApiErr {
    status: StatusCode,
    /// the JSON body; always has "error"
    body: Value,
    /// seconds, sent as a Retry-After header
    retry_after: Option<u64>,
}
impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        let mut r = (self.status, axum::Json(self.body)).into_response();
        if let Some(s) = self.retry_after {
            r.headers_mut().insert(axum::http::header::RETRY_AFTER, s.into());
        }
        r
    }
}
fn err(status: StatusCode, msg: impl Into<String>) -> ApiErr {
    ApiErr { status, body: json!({"error": msg.into()}), retry_after: None }
}
fn bad(s: impl Into<String>) -> ApiErr {
    err(StatusCode::BAD_REQUEST, s)
}
fn internal(e: impl std::fmt::Display) -> ApiErr {
    err(StatusCode::INTERNAL_SERVER_ERROR, format!("internal error: {e}"))
}

// ---------- database ----------
#[cfg(test)]
fn open_db(path: &std::path::Path) -> rusqlite::Result<Connection> {
    open_db_with(path, None)
}

/// Opens (and migrates) the database and recovers from a stop: each job left running is first stopped with the kill
/// command (`<kill> <job id>`, best effort, at most 10 s each), so an orphaned check cannot keep running, then queued
/// again (it keeps its attempts count); an open batch whose jobs are all finished gets its batch.done.
fn open_db_with(path: &std::path::Path, kill: Option<&[String]>) -> rusqlite::Result<Connection> {
    let mut c = Connection::open(path)?;
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
         CREATE TABLE IF NOT EXISTS batches(
           id TEXT PRIMARY KEY, key_id TEXT NOT NULL, created INTEGER NOT NULL, oma_commit TEXT NOT NULL,
           callback_url TEXT, mode TEXT NOT NULL, state TEXT NOT NULL, last_pick INTEGER NOT NULL DEFAULT 0,
           winner TEXT);
         CREATE TABLE IF NOT EXISTS jobs(
           id TEXT PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES batches(id) ON DELETE CASCADE, n INTEGER NOT NULL,
           client_id TEXT NOT NULL, path TEXT NOT NULL, content BLOB NOT NULL, state TEXT NOT NULL,
           result TEXT, created INTEGER NOT NULL, started INTEGER, finished INTEGER);
         CREATE INDEX IF NOT EXISTS jobs_batch ON jobs(batch_id, state, n);
         CREATE INDEX IF NOT EXISTS jobs_state ON jobs(state);
         CREATE TABLE IF NOT EXISTS events(
           seq INTEGER PRIMARY KEY AUTOINCREMENT, batch_id TEXT NOT NULL, created INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS events_batch ON events(batch_id, seq);
         CREATE TABLE IF NOT EXISTS receipts(
           seq INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL, key_id TEXT NOT NULL,
           owner TEXT NOT NULL, record TEXT NOT NULL, sig TEXT NOT NULL, created INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS receipts_created ON receipts(created);
         CREATE TABLE IF NOT EXISTS outbox(
           seq INTEGER PRIMARY KEY, url TEXT NOT NULL, key_id TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
           next_at INTEGER NOT NULL, created INTEGER NOT NULL, last_error TEXT);",
    )?;
    migrate(&c)?;
    // Retention: a file's content is kept only until its job is final; then only its sha256 and size stay.
    let cols: Vec<String> = c.prepare("SELECT name FROM pragma_table_info('jobs')")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    if !cols.iter().any(|n| n == "content_sha256") {
        c.execute_batch("ALTER TABLE jobs ADD COLUMN content_sha256 TEXT; ALTER TABLE jobs ADD COLUMN content_bytes INTEGER;")?;
    }
    c.create_scalar_function("lts_sha256", 1, rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let b: Vec<u8> = ctx.get(0)?;
        Ok(sha256_hex(&b))
    })?;
    c.execute("UPDATE jobs SET content_sha256=lts_sha256(content), content_bytes=length(content) WHERE content_sha256 IS NULL", [])?;
    let scrubbed = c.execute(
        "UPDATE jobs SET content=X'' WHERE state NOT IN ('queued','running') AND length(content)>0", [])?;
    if scrubbed > 0 {
        eprintln!("retention: erased the content of {scrubbed} finished job(s)");
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    // A job that was running when the process stopped is checked again (after its old check is stopped); its content
    // is still there (erased only once a job is final).
    let orphans: Vec<String> = c
        .prepare("SELECT id FROM jobs WHERE state='running'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(k) = kill {
        for jid in &orphans {
            run_kill_blocking(k, jid, Duration::from_secs(10));
        }
    }
    c.execute("UPDATE jobs SET state='queued', started=NULL WHERE state='running'", [])?;
    // Jobs queued before the order key existed sort by their batch's arrival (seconds -> ms -> * 1000, as new ones).
    c.execute(
        "UPDATE jobs SET ord=(SELECT b.created*1000000 FROM batches b WHERE b.id=jobs.batch_id)
         WHERE ord IS NULL AND state='queued'",
        [],
    )?;
    // A crash between a job's last result and its batch.done (before results were recorded in one transaction).
    let tx = c.transaction()?;
    let stuck: Vec<String> = tx
        .prepare(
            "SELECT b.id FROM batches b WHERE b.state='open'
             AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.batch_id=b.id AND j.state IN ('queued','running'))",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for bid in &stuck {
        maybe_finish_batch(&tx, bid)?;
    }
    tx.commit()?;
    if !orphans.is_empty() || !stuck.is_empty() {
        eprintln!("startup: {} running job(s) requeued, {} finished batch(es) closed", orphans.len(), stuck.len());
    }
    Ok(c)
}

/// Runs `<kill...> <job id>` and waits at most `limit` for it (then kills it); errors are only logged.
fn run_kill_blocking(kill: &[String], jid: &str, limit: Duration) {
    let mut child = match std::process::Command::new(&kill[0])
        .args(&kill[1..])
        .arg(jid)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("startup: kill command for {jid} failed to start: {e}");
            return;
        }
    };
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if t0.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                eprintln!("startup: kill command for {jid} did not finish in {} s", limit.as_secs());
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// Columns added after the first release; an existing database gets them with ALTER TABLE (idempotent).
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("batches", "ord", "INTEGER"),
    ("batches", "try_timeout_s", "INTEGER"),
    ("batches", "client_batch_id", "TEXT"),
    ("jobs", "ord", "INTEGER"),
    ("jobs", "attempts", "INTEGER NOT NULL DEFAULT 0"),
    ("batches", "lease_s", "INTEGER"),
    ("batches", "last_touch", "INTEGER"),
    ("batches", "skip_checks", "TEXT"),
];

fn migrate(c: &Connection) -> rusqlite::Result<()> {
    for (table, col, ty) in ADDED_COLUMNS {
        let have: Vec<String> = c
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get::<_, String>("name"))?
            .collect::<rusqlite::Result<_>>()?;
        if !have.iter().any(|h| h == col) {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"))?;
        }
    }
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS jobs_state_ord ON jobs(state, ord);
         CREATE UNIQUE INDEX IF NOT EXISTS batches_client ON batches(key_id, client_batch_id) WHERE client_batch_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS batches_state ON batches(state);",
    )
}

/// Appends an event (and its webhook, if the batch has a callback URL). Caller holds the db lock.
/// A shadow batch's (skip_checks) results all say so, whoever made them (the checker, a timeout, a cancel, a lease
/// expiry): shadow: true, parity: "shadow", never an official verdict.
fn shadow_mark(skip: &Option<String>, result: &mut Value) {
    if skip.as_deref().is_some_and(|s| !s.is_empty()) && result.is_object() {
        result["shadow"] = json!(true);
        result["parity"] = json!("shadow");
    }
}

fn add_event(c: &Connection, batch_id: &str, kind: &str, mut data: Value) -> rusqlite::Result<i64> {
    let (cb, key, skip): (Option<String>, String, Option<String>) = c.query_row(
        "SELECT callback_url, key_id, skip_checks FROM batches WHERE id=?1",
        [batch_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if let Some(r) = data.get_mut("result") {
        shadow_mark(&skip, r);
    }
    c.execute("INSERT INTO events(batch_id, created, body) VALUES(?1, ?2, '')", params![batch_id, now_s()])?;
    let seq = c.last_insert_rowid();
    let body = json!({"event_id": seq, "type": kind, "batch_id": batch_id, "created": now_s(), "data": data});
    c.execute("UPDATE events SET body=?1 WHERE seq=?2", params![body.to_string(), seq])?;
    if let Some(url) = cb {
        c.execute(
            "INSERT INTO outbox(seq, url, key_id, next_at, created) VALUES(?1, ?2, ?3, ?4, ?4)",
            params![seq, url, key, now_s()],
        )?;
    }
    Ok(seq)
}

fn job_json(row: &rusqlite::Row) -> rusqlite::Result<Value> {
    let result: Option<String> = row.get("result")?;
    let sha: Option<String> = row.get("content_sha256")?;
    // every final result names the sha256 of the bytes it is about, also those the gateway made itself (cancel,
    // try timeout, lease expiry), which never saw a worker
    let result = result.and_then(|s| serde_json::from_str::<Value>(&s).ok()).map(|mut v| {
        if let (Some(o), Some(h)) = (v.as_object_mut(), sha.as_ref()) {
            o.entry("content_sha256").or_insert_with(|| json!(h));
        }
        v
    });
    Ok(json!({
        "job_id": row.get::<_, String>("id")?,
        "id": row.get::<_, String>("client_id")?,
        "path": row.get::<_, String>("path")?,
        "state": row.get::<_, String>("state")?,
        "result": result,
        "queued_at": row.get::<_, i64>("created")?,
        "started_at": row.get::<_, Option<i64>>("started")?,
        "finished_at": row.get::<_, Option<i64>>("finished")?,
        "order": row.get::<_, Option<i64>>("ord")?,
        "attempts": row.get::<_, Option<i64>>("attempts")?.unwrap_or(0),
        // sha256 (hex) and size of the exact bytes submitted for this job (= the bytes checked); kept after retention
        "content_sha256": sha,
        "content_bytes": row.get::<_, Option<i64>>("content_bytes")?,
    }))
}

/// Emits batch.done once no job of the batch is queued or running. Caller holds the db lock.
fn maybe_finish_batch(c: &Connection, batch_id: &str) -> rusqlite::Result<bool> {
    let state: String = c.query_row("SELECT state FROM batches WHERE id=?1", [batch_id], |r| r.get(0))?;
    if state == "done" {
        return Ok(false);
    }
    let open: i64 = c.query_row(
        "SELECT count(*) FROM jobs WHERE batch_id=?1 AND state IN ('queued','running')",
        [batch_id],
        |r| r.get(0),
    )?;
    if open > 0 {
        return Ok(false);
    }
    let mut counts = serde_json::Map::new();
    {
        let mut st = c.prepare("SELECT state, count(*) FROM jobs WHERE batch_id=?1 GROUP BY state")?;
        let rows = st.query_map([batch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (s, n) = r?;
            counts.insert(s, json!(n));
        }
    }
    let mut verdicts = serde_json::Map::new();
    {
        let mut st = c.prepare(
            "SELECT coalesce(json_extract(result,'$.verdict'),'none'), count(*) FROM jobs WHERE batch_id=?1 GROUP BY 1",
        )?;
        let rows = st.query_map([batch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (s, n) = r?;
            verdicts.insert(s, json!(n));
        }
    }
    let winner: Option<String> = c.query_row("SELECT winner FROM batches WHERE id=?1", [batch_id], |r| r.get(0))?;
    c.execute("UPDATE batches SET state='done' WHERE id=?1", [batch_id])?;
    add_event(c, batch_id, "batch.done", json!({"states": counts, "verdicts": verdicts, "winner_job_id": winner}))?;
    Ok(true)
}

// ---------- auth ----------
/// Checks the three signature headers against the body; returns the key id.
fn authenticate(app: &App, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<String, ApiErr> {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let unauth = |m: &str| err(StatusCode::UNAUTHORIZED, m.to_owned());
    let key = h("x-lf-key").ok_or_else(|| unauth("missing X-LF-Key"))?;
    let ts = h("x-lf-timestamp").ok_or_else(|| unauth("missing X-LF-Timestamp"))?;
    let sig = h("x-lf-signature").ok_or_else(|| unauth("missing X-LF-Signature"))?.to_ascii_lowercase();
    let secret = app.keys.get(&key).ok_or_else(|| unauth("unknown key"))?;
    let t: i64 = ts.parse().map_err(|_| unauth("bad timestamp"))?;
    if (now_s() - t).abs() > SKEW_S {
        return Err(unauth("timestamp more than 5 minutes off"));
    }
    // The signed path is the request target: the path, plus ?query when there is one.
    let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path());
    let want = sign(secret, &ts, method.as_str(), pq, body);
    let ok: bool = subtle::ConstantTimeEq::ct_eq(want.as_bytes(), sig.as_bytes()).into();
    if !ok {
        return Err(unauth("bad signature"));
    }
    // A signature is good once (replays within the clock window are refused).
    let mut seen = app.seen_sigs.lock().unwrap();
    let cut = now_s() - 2 * SKEW_S;
    while seen.1.front().is_some_and(|(t, _)| *t < cut) {
        let (_, s) = seen.1.pop_front().unwrap();
        seen.0.remove(&s);
    }
    if !seen.0.insert(sig.clone()) {
        return Err(unauth("signature already used"));
    }
    seen.1.push_back((now_s(), sig));
    Ok(key)
}

// ---------- handlers ----------
/// Before reading a body: the key must be known and the timestamp fresh, so strangers cannot make us buffer bodies.
fn precheck(app: &App, headers: &HeaderMap) -> Result<(), ApiErr> {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    let unauth = |m: &str| err(StatusCode::UNAUTHORIZED, m.to_owned());
    let key = h("x-lf-key").ok_or_else(|| unauth("missing X-LF-Key"))?;
    if !app.keys.contains_key(key) {
        return Err(unauth("unknown key"));
    }
    let t: i64 = h("x-lf-timestamp").and_then(|t| t.parse().ok()).ok_or_else(|| unauth("bad timestamp"))?;
    if (now_s() - t).abs() > SKEW_S {
        return Err(unauth("timestamp more than 5 minutes off"));
    }
    h("x-lf-signature").ok_or_else(|| unauth("missing X-LF-Signature"))?;
    Ok(())
}

async fn read_body(app: &App, req: axum::extract::Request) -> Result<(Method, Uri, HeaderMap, Bytes), ApiErr> {
    let (parts, body) = req.into_parts();
    precheck(app, &parts.headers)?;
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| err(StatusCode::PAYLOAD_TOO_LARGE, format!("body over {} MiB or unreadable", MAX_BODY_BYTES >> 20)))?;
    Ok((parts.method, parts.uri, parts.headers, bytes))
}

#[derive(Deserialize)]
struct FileIn {
    id: Option<String>,
    path: String,
    content: String,
    /// queue position: smaller runs first, across all batches
    #[serde(default)]
    order: Option<i64>,
}
#[derive(Deserialize)]
struct BatchIn {
    #[serde(default)]
    oma_commit: Option<String>,
    files: Vec<FileIn>,
    callback_url: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    /// default queue position of the batch's files
    #[serde(default)]
    order: Option<i64>,
    /// limit of one try of a job, 60..=3600 s, never above LTS_TIMEOUT_S
    #[serde(default)]
    try_timeout_s: Option<i64>,
    /// the caller's own id of the batch: a repeated POST with the same id returns the batch made the first time
    #[serde(default)]
    client_batch_id: Option<String>,
    /// 60..=7200 s: when the owner has not touched the batch (GET it or its events, GET /v1/events, POST .../renew)
    /// for this long, its queued jobs are cancelled ("lease expired")
    #[serde(default)]
    lease_s: Option<i64>,
    /// shadow runs only (a key in LTS_SHADOW_KEYS): checks the checker leaves out, today only "shortest" (the
    /// shortest-proof / already-on-main rule). Every result of such a batch says `parity: "shadow"` and
    /// `shadow: true`: never an official verdict.
    #[serde(default)]
    skip_checks: Option<Vec<String>>,
}

const TRY_TIMEOUT_RANGE: std::ops::RangeInclusive<i64> = 60..=3600;
const LEASE_RANGE: std::ops::RangeInclusive<i64> = 60..=7200;
/// how often the janitor looks for expired leases
const LEASE_CHECK_EVERY: Duration = Duration::from_secs(15);
/// Retention: how often the janitor truncates the WAL (besides after each final job).
const WAL_TRUNCATE_EVERY: Duration = Duration::from_secs(60);
/// at most this much of a checker's stdout and of its stderr is kept; the rest is read and dropped
const MAX_CHECK_OUTPUT: usize = 4 << 20;

fn valid_client_batch_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// What POST /v1/batches answered when the batch was made: {batch_id, jobs: [{id, job_id, path}]}.
fn batch_created_view(c: &Connection, bid: &str) -> rusqlite::Result<Value> {
    let mut st = c.prepare("SELECT client_id, id, path FROM jobs WHERE batch_id=?1 ORDER BY n")?;
    let jobs: Vec<Value> = st
        .query_map([bid], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "job_id": r.get::<_, String>(1)?, "path": r.get::<_, String>(2)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({"batch_id": bid, "jobs": jobs}))
}

fn valid_path(p: &str) -> bool {
    // a plain file name, optionally under one directory (the site sends proofs/<id>.lean and the like)
    let name = p.rsplit('/').next().unwrap_or("");
    let dir_ok = match p.split_once('/') {
        None => true,
        Some((d, _)) => !d.is_empty() && d.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
    };
    dir_ok
        && p.matches('/').count() <= 1
        && name.ends_with(".lean")
        && name.len() > 5
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.'-".contains(c))
}

/// Makes a batch; the bool is true when `client_batch_id` named a batch that already exists (nothing new is made).
fn create_batch(app: &App, key: &str, b: BatchIn) -> Result<(Value, bool), ApiErr> {
    if b.files.is_empty() || b.files.len() > MAX_FILES {
        return Err(bad(format!("files: 1 to {MAX_FILES} per batch")));
    }
    let commit = b.oma_commit.clone().unwrap_or_default().to_ascii_lowercase();
    if !commit.is_empty() && !(commit.len() >= 7 && commit.len() <= 64 && commit.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err(bad("oma_commit: optional, a hex commit id"));
    }
    let skip = b.skip_checks.clone().unwrap_or_default();
    if !skip.is_empty() {
        if !app.cfg.shadow_keys.contains(key) {
            return Err(bad("skip_checks: only for a shadow key"));
        }
        if skip.len() > 4 || skip.iter().any(|c| c != "shortest") {
            return Err(bad("skip_checks: only [\"shortest\"]"));
        }
    }
    let skip_checks: Option<String> = if skip.is_empty() { None } else { Some(skip.join(",")) };
    let mode = b.mode.unwrap_or_else(|| "all".into());
    if mode != "all" && mode != "first_ok" {
        return Err(bad("mode: all or first_ok"));
    }
    if let Some(u) = &b.callback_url {
        if !u.starts_with("https://") || u.len() > 2000 {
            return Err(bad("callback_url: an https:// URL"));
        }
    }
    if let Some(id) = &b.client_batch_id {
        if !valid_client_batch_id(id) {
            return Err(bad("client_batch_id: 1 to 128 characters, letters, digits, _ . : -"));
        }
    }
    let try_timeout_s = match b.try_timeout_s {
        Some(t) if !TRY_TIMEOUT_RANGE.contains(&t) => {
            return Err(bad(format!(
                "try_timeout_s: {} to {} s",
                TRY_TIMEOUT_RANGE.start(),
                TRY_TIMEOUT_RANGE.end()
            )));
        }
        Some(t) => (t as u64).min(app.cfg.timeout.as_secs()),
        None => app.cfg.try_timeout.as_secs(),
    }
    .min(app.cfg.key_max_try.get(key).copied().unwrap_or(u64::MAX));
    if b.lease_s.is_some_and(|l| !LEASE_RANGE.contains(&l)) {
        return Err(bad(format!("lease_s: {} to {} s", LEASE_RANGE.start(), LEASE_RANGE.end())));
    }
    for f in &b.files {
        if !valid_path(&f.path) {
            return Err(bad(format!("path {:?}: a file name like Main.lean or proofs/<id>.lean (letters, digits, _ . ' -)", f.path)));
        }
        if f.content.len() > MAX_FILE_BYTES {
            return Err(bad(format!("path {:?}: over {} bytes (2 MiB)", f.path, MAX_FILE_BYTES)));
        }
    }
    let mut guard = app.db.lock().unwrap();
    // The duplicate check, the limits and the insert are one transaction under the db lock: two POSTs cannot both
    // pass a limit that only one of them fits under.
    let tx = guard.transaction().map_err(internal)?;
    let c = &tx;
    if let Some(id) = &b.client_batch_id {
        let old: Option<String> = c
            .query_row("SELECT id FROM batches WHERE key_id=?1 AND client_batch_id=?2", params![key, id], |r| r.get(0))
            .optional()
            .map_err(internal)?;
        if let Some(bid) = old {
            let mut v = batch_created_view(c, &bid).map_err(internal)?;
            v["duplicate"] = json!(true);
            return Ok((v, true));
        }
    }
    let open: i64 = c
        .query_row(
            "SELECT count(*) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.state IN ('queued','running')",
            [key],
            |r| r.get(0),
        )
        .map_err(internal)?;
    let (max_open, per_min) = app.cfg.key_limits.get(key).copied().unwrap_or((app.cfg.max_queued, 0));
    if open + b.files.len() as i64 > max_open.min(app.cfg.max_queued) {
        return Err(err(StatusCode::TOO_MANY_REQUESTS, format!("{open} jobs already open for this key")));
    }
    if per_min > 0 {
        let recent: i64 = c
            .query_row(
                "SELECT count(*) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.created > ?2",
                params![key, now_s() - 60],
                |r| r.get(0),
            )
            .map_err(internal)?;
        if recent + b.files.len() as i64 > per_min {
            return Err(err(StatusCode::TOO_MANY_REQUESTS, format!("rate limit: {per_min} files a minute for this key")));
        }
    }
    let open_bytes: i64 = c
        .query_row(
            "SELECT coalesce(sum(length(j.content)),0) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.state IN ('queued','running')",
            [key],
            |r| r.get(0),
        )
        .map_err(internal)?;
    let new_bytes: i64 = b.files.iter().map(|f| f.content.len() as i64).sum();
    if open_bytes + new_bytes > MAX_OPEN_BYTES {
        return Err(err(StatusCode::TOO_MANY_REQUESTS, format!("{open_bytes} bytes already queued for this key (limit 2 GiB)")));
    }
    // global admission: the queue across all keys is bounded, so callers back off instead of piling up work
    let queued_all: i64 = c.query_row("SELECT count(*) FROM jobs WHERE state='queued'", [], |r| r.get(0)).map_err(internal)?;
    let limit = app.cfg.max_queued_all;
    if queued_all + b.files.len() as i64 > limit {
        let retry = retry_after_s(app, c, queued_all).map_err(internal)?;
        let msg = if b.files.len() as i64 > limit {
            format!("queue full: a batch of {} files is over the limit of {limit} queued jobs; split it", b.files.len())
        } else {
            format!("queue full: {queued_all} jobs queued, limit {limit}; retry after {retry} s")
        };
        return Err(ApiErr {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: json!({"error": msg, "queued_all": queued_all, "limit": limit, "retry_after_s": retry}),
            retry_after: Some(retry),
        });
    }
    let bid = new_id("b");
    let now = now_s();
    tx.execute(
        "INSERT INTO batches(id, key_id, created, oma_commit, callback_url, mode, state, ord, try_timeout_s, client_batch_id,
                             lease_s, last_touch, skip_checks)
         VALUES(?1,?2,?3,?4,?5,?6,'open',?7,?8,?9,?10,?3,?11)",
        params![bid, key, now, commit, b.callback_url, mode, b.order, try_timeout_s as i64, b.client_batch_id, b.lease_s,
                skip_checks],
    )
    .map_err(internal)?;
    // without an order key, jobs sort by arrival
    let batch_ord = b.order.unwrap_or_else(|| now_ms() * 1000);
    let mut jobs = vec![];
    for (n, f) in b.files.into_iter().enumerate() {
        let jid = new_id("j");
        let cid = f.id.unwrap_or_else(|| n.to_string());
        tx.execute(
            "INSERT INTO jobs(id, batch_id, n, client_id, path, content, state, created, ord, content_sha256, content_bytes)
             VALUES(?1,?2,?3,?4,?5,?6,'queued',?7,?8,?9,?10)",
            params![jid, bid, n as i64, cid, f.path, f.content.as_bytes(), now_s(), f.order.unwrap_or(batch_ord),
                    sha256_hex(f.content.as_bytes()), f.content.len() as i64],
        )
        .map_err(internal)?;
        jobs.push(json!({"id": cid, "job_id": jid, "path": f.path}));
    }
    tx.commit().map_err(internal)?;
    drop(guard);
    app.queue_bell.notify_waiters();
    Ok((json!({"batch_id": bid, "jobs": jobs}), false))
}

/// The reader may read the batch: it owns it (Ok(true)) or holds a read grant for its owner (Ok(false)); else 404.
fn readable_batch(cfg: &Cfg, c: &Connection, key: &str, bid: &str) -> Result<bool, ApiErr> {
    let owner: Option<String> =
        c.query_row("SELECT key_id FROM batches WHERE id=?1", [bid], |r| r.get(0)).optional().map_err(internal)?;
    match owner {
        Some(k) if k == key => Ok(true),
        Some(k) if may_read(cfg, key, &k) => Ok(false),
        _ => Err(err(StatusCode::NOT_FOUND, "no such batch")),
    }
}

fn may_read(cfg: &Cfg, reader: &str, owner: &str) -> bool {
    reader == owner || cfg.read_grants.get(reader).is_some_and(|o| o.iter().any(|x| x == owner))
}

fn owned_batch(c: &Connection, key: &str, bid: &str) -> Result<(), ApiErr> {
    let owner: Option<String> =
        c.query_row("SELECT key_id FROM batches WHERE id=?1", [bid], |r| r.get(0)).optional().map_err(internal)?;
    match owner {
        Some(k) if k == key => Ok(()),
        _ => Err(err(StatusCode::NOT_FOUND, "no such batch")),
    }
}

/// The owner showed it is still there: a batch with a lease starts a new lease period. Caller holds the db lock.
fn touch_batch(c: &Connection, bid: &str) -> rusqlite::Result<()> {
    c.execute("UPDATE batches SET last_touch=?2 WHERE id=?1 AND lease_s IS NOT NULL", params![bid, now_s()])?;
    Ok(())
}

/// GET /v1/events touches every open batch of the key that has a lease. Caller holds the db lock.
fn touch_key(c: &Connection, key: &str) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE batches SET last_touch=?2 WHERE key_id=?1 AND state='open' AND lease_s IS NOT NULL",
        params![key, now_s()],
    )
}

/// The end of the batch's lease (unix s), or None without a lease.
fn lease_until(c: &Connection, bid: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row("SELECT last_touch + lease_s FROM batches WHERE id=?1", [bid], |r| r.get(0))
}

/// Cancels the queued jobs of every open batch whose lease ran out (running ones finish), one transaction per batch.
/// Returns the number of jobs cancelled.
fn expire_leases(app: &App) -> rusqlite::Result<usize> {
    let mut guard = app.db.lock().unwrap();
    let expired: Vec<String> = guard
        .prepare(
            "SELECT id FROM batches WHERE state='open' AND lease_s IS NOT NULL
             AND coalesce(last_touch, created) + lease_s < ?1",
        )?
        .query_map([now_s()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut n = 0;
    for bid in expired {
        let tx = guard.transaction()?;
        let jobs: Vec<(String, String, String)> = tx
            .prepare("SELECT id, client_id, path FROM jobs WHERE batch_id=?1 AND state='queued' ORDER BY n")?
            .query_map([&bid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let result = json!({"verdict": null, "reason": "lease expired"});
        for (jid, client_id, path) in &jobs {
            finalize_job(&tx, jid, "cancelled", &result)?;
            let data = json!({"job_id": jid, "id": client_id, "path": path, "state": "cancelled", "result": result});
            add_event(&tx, &bid, "job.failed", data)?;
        }
        maybe_finish_batch(&tx, &bid)?;
        tx.commit()?;
        if !jobs.is_empty() {
            truncate_wal(&guard);
            eprintln!("lease of {bid} expired: {} queued job(s) cancelled", jobs.len());
        }
        n += jobs.len();
    }
    Ok(n)
}

fn batch_view(c: &Connection, bid: &str) -> Result<Value, ApiErr> {
    type Row = (i64, String, String, String, Option<String>, Option<String>, Option<i64>, Option<i64>, Option<String>);
    let (created, commit, mode, state, cb, winner, ord, try_timeout_s, cbid): Row = c
        .query_row(
            "SELECT created, oma_commit, mode, state, callback_url, winner, ord, try_timeout_s, client_batch_id
             FROM batches WHERE id=?1",
            [bid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
        )
        .map_err(internal)?;
    let mut st = c.prepare("SELECT * FROM jobs WHERE batch_id=?1 ORDER BY n").map_err(internal)?;
    let jobs: Vec<Value> = st.query_map([bid], job_json).map_err(internal)?.filter_map(Result::ok).collect();
    let last: i64 =
        c.query_row("SELECT coalesce(max(seq),0) FROM events WHERE batch_id=?1", [bid], |r| r.get(0)).map_err(internal)?;
    let (lease_s, last_touch): (Option<i64>, Option<i64>) = c
        .query_row("SELECT lease_s, last_touch FROM batches WHERE id=?1", [bid], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(internal)?;
    let until = lease_s.zip(last_touch).map(|(l, t)| l + t);
    Ok(json!({"batch_id": bid, "created": created, "oma_commit": commit, "mode": mode, "state": state,
              "callback_url": cb, "winner_job_id": winner, "last_event_id": last, "order": ord,
              "try_timeout_s": try_timeout_s, "client_batch_id": cbid, "lease_s": lease_s, "lease_until": until,
              "jobs": jobs}))
}

/// Retention: the one way a job becomes final (done, failed, cancelled). Its content is erased in the same statement
/// (its sha256 and size stay); call truncate_wal once the transaction is committed.
fn finalize_job(c: &Connection, jid: &str, state: &str, result: &Value) -> rusqlite::Result<usize> {
    let skip: Option<String> = c
        .query_row("SELECT b.skip_checks FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE j.id=?1", [jid], |r| r.get(0))
        .optional()?
        .flatten();
    let mut result = result.clone();
    shadow_mark(&skip, &mut result);
    c.execute(
        "UPDATE jobs SET state=?2, finished=?3, result=?4, content=X'' WHERE id=?1",
        params![jid, state, now_s(), result.to_string()],
    )
}

/// Retention: the WAL still holds page images with erased content until it is truncated (outside a transaction).
fn truncate_wal(c: &Connection) {
    if c.is_autocommit() {
        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

fn cancel_jobs(app: &App, c: &Connection, bid: &str, except: Option<&str>) -> rusqlite::Result<usize> {
    let mut st = c.prepare("SELECT id, state FROM jobs WHERE batch_id=?1 AND state IN ('queued','running')")?;
    let rows: Vec<(String, String)> =
        st.query_map([bid], |r| Ok((r.get(0)?, r.get(1)?)))?.filter_map(Result::ok).collect();
    let mut n = 0;
    for (jid, state) in rows {
        if Some(jid.as_str()) == except {
            continue;
        }
        cancel_job(app, c, &jid, &state)?;
        n += 1;
    }
    if n > 0 {
        truncate_wal(c); // no-op inside a transaction: its caller truncates after the commit
    }
    Ok(n)
}

fn cancelled_result() -> Value {
    json!({"verdict": null, "reason": "cancelled"})
}

/// Marks one queued or running job cancelled; a running check is stopped. Caller holds the db lock.
fn cancel_job(app: &App, c: &Connection, jid: &str, state: &str) -> rusqlite::Result<()> {
    if state == "running" {
        if let Some(tx) = app.cancels.lock().unwrap().remove(jid) {
            let _ = tx.send(());
        }
    }
    finalize_job(c, jid, "cancelled", &cancelled_result())?;
    Ok(())
}

/// DELETE /v1/jobs/{id}: cancels one job of the key and records a job.failed event for it. Caller holds the db lock.
fn cancel_one(app: &App, c: &Connection, key: &str, jid: &str) -> Result<Value, ApiErr> {
    let row: Option<(String, String, String, String, String)> = c
        .query_row(
            "SELECT b.key_id, j.batch_id, j.state, j.client_id, j.path FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE j.id=?1",
            [jid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(internal)?;
    let Some((_, bid, state, client_id, path)) = row.filter(|r| r.0 == key) else {
        return Err(err(StatusCode::NOT_FOUND, "no such job"));
    };
    if state != "queued" && state != "running" {
        return Ok(json!({"job_id": jid, "batch_id": bid, "cancelled": false, "state": state}));
    }
    cancel_job(app, c, jid, &state).map_err(internal)?;
    let data = json!({"job_id": jid, "id": client_id, "path": path, "state": "cancelled", "result": cancelled_result()});
    add_event(c, &bid, "job.failed", data).map_err(internal)?;
    maybe_finish_batch(c, &bid).map_err(internal)?;
    Ok(json!({"job_id": jid, "batch_id": bid, "cancelled": true, "state": "cancelled"}))
}

async fn delete_job(State(app): State<Shared>, Path(jid): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let v = {
            let mut c = app.db.lock().unwrap();
            let tx = c.transaction().map_err(internal)?;
            let v = cancel_one(&app, &tx, &key, &jid)?;
            tx.commit().map_err(internal)?;
            truncate_wal(&c);
            v
        };
        app.event_bell.notify_waiters();
        app.outbox_bell.notify_waiters();
        Ok::<_, ApiErr>(v)
    }
    .await;
    match r {
        Ok(v) if v["cancelled"] == json!(true) => (StatusCode::ACCEPTED, axum::Json(v)).into_response(),
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Durations (s) of the tries that finished in the last hour, sorted.
fn recent_durations(c: &Connection) -> rusqlite::Result<Vec<i64>> {
    let mut st = c.prepare(
        "SELECT finished-started FROM jobs WHERE state IN ('done','failed') AND started IS NOT NULL AND finished>=?1",
    )?;
    let mut d: Vec<i64> = st.query_map([now_s() - 3600], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    d.sort_unstable();
    Ok(d)
}

/// Nearest-rank percentile of sorted values.
fn percentile(d: &[i64], p: f64) -> Option<i64> {
    (!d.is_empty()).then(|| d[((p * d.len() as f64).ceil() as usize).clamp(1, d.len()) - 1])
}

/// When to come back after a 429 for a full queue: the time the workers need to drain what is queued at the recent
/// median try time (60 s when nothing finished lately), 15..=600 s.
fn retry_after_s(app: &App, c: &Connection, queued_all: i64) -> rusqlite::Result<u64> {
    let p50 = percentile(&recent_durations(c)?, 0.5).unwrap_or(60).max(1);
    let workers = (app.cfg.workers as i64).max(1);
    Ok((p50.saturating_mul(queued_all.max(1)) / workers).clamp(15, 600) as u64)
}

/// GET /v1/capacity for one key. Caller holds the db lock.
fn capacity(app: &App, c: &Connection, key: &str) -> rusqlite::Result<Value> {
    let count = |sql: &str, p: &[&dyn rusqlite::ToSql]| c.query_row(sql, p, |r| r.get::<_, i64>(0));
    let running = count("SELECT count(*) FROM jobs WHERE state='running'", &[])?;
    let queued_all = count("SELECT count(*) FROM jobs WHERE state='queued'", &[])?;
    let queued = count(
        "SELECT count(*) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.state='queued'",
        &[&key],
    )?;
    let oldest: Option<i64> = c.query_row("SELECT min(ord) FROM jobs WHERE state='queued'", [], |r| r.get(0))?;
    let d = recent_durations(c)?;
    let workers = app.cfg.workers as i64;
    let limit = app.cfg.max_queued_all;
    // shared room above is the same for every key; a restricted key also sees its own caps
    let (key_max_open, key_per_min) = app.cfg.key_limits.get(key).copied().unwrap_or((app.cfg.max_queued, 0));
    let key_open = count(
        "SELECT count(*) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.state IN ('queued','running')",
        &[&key],
    )?;
    let key_recent = count(
        "SELECT count(*) FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE b.key_id=?1 AND j.created > ?2",
        &[&key, &(now_s() - 60)],
    )?;
    let key_room = (key_max_open.min(app.cfg.max_queued) - key_open)
        .min(if key_per_min > 0 { key_per_min - key_recent } else { i64::MAX })
        .max(0);
    Ok(json!({
        "key": {"open": key_open, "max_open": key_max_open.min(app.cfg.max_queued),
                "files_per_min": if key_per_min > 0 { json!(key_per_min) } else { Value::Null },
                "files_last_min": key_recent, "room": key_room},
        "workers": workers, "running": running, "queued": queued, "queued_all": queued_all,
        "limit_queued_all": limit, "room": (limit - queued_all).max(0),
        "free_slots": (workers - running).max(0), "oldest_queued_order": oldest,
        "recent": {"n": d.len(), "p50_s": percentile(&d, 0.5), "p95_s": percentile(&d, 0.95)},
    }))
}

async fn get_capacity(State(app): State<Shared>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let c = app.db.lock().unwrap();
        capacity(&app, &c, &key).map_err(internal)
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn guarded(app: &Shared, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<String, ApiErr> {
    authenticate(app, method, uri, headers, body)
}

async fn post_batch(State(app): State<Shared>, req: axum::extract::Request) -> Response {
    let r = async {
        let (method, uri, headers, body) = read_body(&app, req).await?;
        let key = guarded(&app, &method, &uri, &headers, &body).await?;
        let b: BatchIn = serde_json::from_slice(&body).map_err(|e| bad(format!("bad JSON: {e}")))?;
        let a = app.clone();
        tokio::task::spawn_blocking(move || create_batch(&a, &key, b)).await.map_err(internal)?
    }
    .await;
    match r {
        Ok((v, true)) => (StatusCode::OK, axum::Json(v)).into_response(),
        Ok((v, false)) => (StatusCode::ACCEPTED, axum::Json(v)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn get_batch(
    State(app): State<Shared>,
    Path(bid): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let c = app.db.lock().unwrap();
        if readable_batch(&app.cfg, &c, &key, &bid)? {
            touch_batch(&c, &bid).map_err(internal)?;
        }
        batch_view(&c, &bid)
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn delete_batch(
    State(app): State<Shared>,
    Path(bid): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let mut c = app.db.lock().unwrap();
        owned_batch(&c, &key, &bid)?;
        let tx = c.transaction().map_err(internal)?;
        let n = cancel_jobs(&app, &tx, &bid, None).map_err(internal)?;
        maybe_finish_batch(&tx, &bid).map_err(internal)?;
        tx.commit().map_err(internal)?;
        truncate_wal(&c);
        drop(c);
        app.event_bell.notify_waiters();
        app.outbox_bell.notify_waiters();
        Ok::<_, ApiErr>(json!({"batch_id": bid, "cancelled": n}))
    }
    .await;
    match r {
        Ok(v) => (StatusCode::ACCEPTED, axum::Json(v)).into_response(),
        Err(e) => e.into_response(),
    }
}

/// POST /v1/batches/{id}/renew: the owner is still there; answers {batch_id, lease_until} (null without a lease).
fn renew(c: &Connection, key: &str, bid: &str) -> Result<Value, ApiErr> {
    owned_batch(c, key, bid)?;
    touch_batch(c, bid).map_err(internal)?;
    Ok(json!({"batch_id": bid, "lease_until": lease_until(c, bid).map_err(internal)?}))
}

async fn post_renew(State(app): State<Shared>, Path(bid): Path<String>, req: axum::extract::Request) -> Response {
    let r = async {
        let (method, uri, headers, body) = read_body(&app, req).await?;
        let key = guarded(&app, &method, &uri, &headers, &body).await?;
        let c = app.db.lock().unwrap();
        renew(&c, &key, &bid)
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn get_receipt_key(State(app): State<Shared>) -> Response {
    match &app.cfg.receipts {
        Some(signer) => axum::Json(signer.public_json()).into_response(),
        None => err(StatusCode::NOT_FOUND, "receipts off").into_response(),
    }
}

fn receipt_view(app: &App, c: &Connection, reader: &str, seq: i64) -> Result<Value, ApiErr> {
    let row = c.query_row("SELECT * FROM receipts WHERE seq=?1", [seq], |r| {
        Ok((r.get::<_, String>("owner")?, json!({
            "record": r.get::<_, String>("record")?, "sig": r.get::<_, String>("sig")?,
            "key_id": r.get::<_, String>("key_id")?, "seq": r.get::<_, i64>("seq")?,
            "job_id": r.get::<_, String>("job_id")?
        })))
    }).optional().map_err(internal)?;
    match row {
        Some((owner, value)) if may_read(&app.cfg, reader, &owner) => Ok(value),
        _ => Err(err(StatusCode::NOT_FOUND, "no such receipt")),
    }
}

async fn get_receipt(State(app): State<Shared>, Path(seq): Path<i64>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        receipt_view(&app, &app.db.lock().unwrap(), &key, seq)
    }.await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn get_job(State(app): State<Shared>, Path(jid): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let c = app.db.lock().unwrap();
        let row = c
            .query_row(
                "SELECT j.*, b.key_id AS owner FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE j.id=?1",
                [&jid],
                |r| Ok((r.get::<_, String>("owner")?, job_json(r)?)),
            )
            .optional()
            .map_err(internal)?;
        match row {
            Some((owner, v)) if may_read(&app.cfg, &key, &owner) => Ok(v),
            _ => Err(err(StatusCode::NOT_FOUND, "no such job")),
        }
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct EventsQ {
    after: Option<i64>,
    wait: Option<u64>,
}

async fn get_events(
    State(app): State<Shared>,
    Path(bid): Path<String>,
    Query(q): Query<EventsQ>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let owner = {
            let c = app.db.lock().unwrap();
            let owner = readable_batch(&app.cfg, &c, &key, &bid)?;
            if owner {
                touch_batch(&c, &bid).map_err(internal)?;
            }
            owner
        };
        let after = q.after.unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(60));
        loop {
            let bell = app.event_bell.notified();
            tokio::pin!(bell);
            bell.as_mut().enable();
            let (events, done) = {
                let c = app.db.lock().unwrap();
                let mut st = c
                    .prepare("SELECT body FROM events WHERE batch_id=?1 AND seq>?2 ORDER BY seq LIMIT 500")
                    .map_err(internal)?;
                let ev: Vec<Value> = st
                    .query_map(params![bid, after], |r| r.get::<_, String>(0))
                    .map_err(internal)?
                    .filter_map(|s| s.ok().and_then(|s| serde_json::from_str(&s).ok()))
                    .collect();
                let state: String =
                    c.query_row("SELECT state FROM batches WHERE id=?1", [&bid], |r| r.get(0)).map_err(internal)?;
                // a long-poll keeps the lease for as long as it waits (the owner's only)
                if owner {
                    touch_batch(&c, &bid).map_err(internal)?;
                }
                (ev, state == "done")
            };
            let now = Instant::now();
            if !events.is_empty() || done || now >= deadline {
                let next = events.last().and_then(|e| e["event_id"].as_i64()).unwrap_or(after);
                let all_read = done && events.len() < 500;
                return Ok::<_, ApiErr>(json!({"events": events, "next_after": next, "batch_done": all_read}));
            }
            let _ = tokio::time::timeout(deadline - now, bell).await;
        }
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Events of all batches of one key after `after`, in seq order (at most 500). Each body names its batch_id.
fn key_events(c: &Connection, key: &str, after: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(
        "SELECT e.body FROM events e JOIN batches b ON b.id=e.batch_id WHERE b.key_id=?1 AND e.seq>?2 ORDER BY e.seq LIMIT 500",
    )?;
    let rows = st.query_map(params![key, after], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(|s| s.ok().and_then(|s| serde_json::from_str(&s).ok())).collect())
}

async fn get_key_events(State(app): State<Shared>, Query(q): Query<EventsQ>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let r = async {
        let key = guarded(&app, &method, &uri, &headers, b"").await?;
        let after = q.after.unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(60));
        loop {
            let bell = app.event_bell.notified();
            tokio::pin!(bell);
            bell.as_mut().enable();
            let events = {
                let c = app.db.lock().unwrap();
                touch_key(&c, &key).map_err(internal)?;
                key_events(&c, &key, after).map_err(internal)?
            };
            let now = Instant::now();
            if !events.is_empty() || now >= deadline {
                let next = events.last().and_then(|e| e["event_id"].as_i64()).unwrap_or(after);
                return Ok::<_, ApiErr>(json!({"events": events, "next_after": next}));
            }
            let _ = tokio::time::timeout(deadline - now, bell).await;
        }
    }
    .await;
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct CheckIn {
    #[serde(default)]
    oma_commit: Option<String>,
    path: String,
    content: String,
    id: Option<String>,
    wait_s: Option<u64>,
}

async fn post_check(State(app): State<Shared>, req: axum::extract::Request) -> Response {
    let r = async {
        let (method, uri, headers, body) = read_body(&app, req).await?;
        let key = guarded(&app, &method, &uri, &headers, &body).await?;
        let ci: CheckIn = serde_json::from_slice(&body).map_err(|e| bad(format!("bad JSON: {e}")))?;
        let wait = Duration::from_secs(ci.wait_s.unwrap_or(60).min(60));
        let b = BatchIn {
            oma_commit: ci.oma_commit,
            files: vec![FileIn { id: ci.id, path: ci.path, content: ci.content, order: None }],
            callback_url: None,
            mode: None,
            order: None,
            try_timeout_s: None,
            client_batch_id: None,
            lease_s: None,
            skip_checks: None,
        };
        let a = app.clone();
        let (created, _) = tokio::task::spawn_blocking(move || create_batch(&a, &key, b)).await.map_err(internal)??;
        let jid = created["jobs"][0]["job_id"].as_str().unwrap_or_default().to_owned();
        let deadline = Instant::now() + wait;
        loop {
            let bell = app.event_bell.notified();
            tokio::pin!(bell);
            bell.as_mut().enable();
            let v = {
                let c = app.db.lock().unwrap();
                c.query_row("SELECT * FROM jobs WHERE id=?1", [&jid], job_json).map_err(internal)?
            };
            let st = v["state"].as_str().unwrap_or("");
            let now = Instant::now();
            if !(st == "queued" || st == "running") {
                return Ok::<_, ApiErr>((StatusCode::OK, v));
            }
            if now >= deadline {
                return Ok((StatusCode::ACCEPTED, v));
            }
            let _ = tokio::time::timeout(deadline - now, bell).await;
        }
    }
    .await;
    match r {
        Ok((s, v)) => (s, axum::Json(v)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn health(State(app): State<Shared>) -> Response {
    let c = app.db.lock().unwrap();
    let q = |s: &str| c.query_row("SELECT count(*) FROM jobs WHERE state=?1", [s], |r| r.get::<_, i64>(0)).unwrap_or(-1);
    axum::Json(json!({"ok": true, "queued": q("queued"), "running": q("running"), "workers": app.cfg.workers,
                      "version": env!("CARGO_PKG_VERSION")}))
    .into_response()
}

// ---------- workers ----------
struct Claimed {
    jid: String,
    bid: String,
    path: String,
    commit: String,
    content: Vec<u8>,
    client_id: String,
    timeout: Duration,
    /// tries of this job so far, this one included
    attempt: i64,
    /// the batch's skip_checks ("shortest"), shadow runs only
    skip: Option<String>,
}

/// Takes the next job: strictly the smallest order key across all batches (ties: older batch, then file position).
fn claim(app: &App) -> rusqlite::Result<Option<Claimed>> {
    let c = app.db.lock().unwrap();
    let row = c
        .query_row(
            "SELECT j.id, j.batch_id, j.path, b.oma_commit, j.content, j.client_id, b.try_timeout_s, j.attempts, b.skip_checks
             FROM jobs j JOIN batches b ON b.id=j.batch_id
             WHERE j.state='queued' ORDER BY j.ord, b.created, b.rowid, j.n LIMIT 1",
            [],
            |r| {
                let t: Option<i64> = r.get(6)?;
                let t = t.map(|t| Duration::from_secs(t.max(1) as u64)).unwrap_or(app.cfg.try_timeout);
                Ok(Claimed {
                    jid: r.get(0)?,
                    bid: r.get(1)?,
                    path: r.get(2)?,
                    commit: r.get(3)?,
                    content: r.get(4)?,
                    client_id: r.get(5)?,
                    timeout: t.min(app.cfg.timeout),
                    attempt: r.get::<_, i64>(7)? + 1,
                    skip: r.get(8)?,
                })
            },
        )
        .optional()?;
    if let Some(r) = &row {
        c.execute(
            "UPDATE jobs SET state='running', started=?2, attempts=attempts+1 WHERE id=?1",
            params![r.jid, now_s()],
        )?;
    }
    Ok(row)
}

async fn run_check(app: &App, job: &Claimed, cancel: oneshot::Receiver<()>) -> Value {
    let (jid, path, commit, content, timeout) = (&job.jid, &job.path, &job.commit, &job.content, job.timeout);
    // The checker runs as another user (sudo -u lts): it gets the job as an argument and the file on stdin, makes and
    // removes its own work dir, and answers on stdout. The gateway never shares files with it.
    let mut meta = json!({"job_id": jid, "path": path, "oma_commit": commit, "timeout_s": timeout.as_secs()});
    if let Some(s) = &job.skip {
        meta["skip_checks"] = json!(s.split(',').collect::<Vec<_>>());
    }
    let meta = meta.to_string();
    let t0 = Instant::now();
    let mut cmd = tokio::process::Command::new(&app.cfg.check[0]);
    cmd.args(&app.cfg.check[1..])
        .arg(&meta)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return json!({"verdict": "fault", "reason": format!("server: cannot start the checker: {e}")}),
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let body = content.to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&body).await;
            let _ = stdin.shutdown().await;
        });
    }
    let pid = child.id().map(|p| p as i32);
    // Both pipes are drained to the end (so the checker never blocks on a full pipe), but only the first
    // MAX_CHECK_OUTPUT bytes of each are kept: a runaway output cannot grow the gateway's memory.
    let (Some(so), Some(se)) = (child.stdout.take(), child.stderr.take()) else {
        return json!({"verdict": "fault", "reason": "server: checker pipes missing"});
    };
    let run = async {
        let (o, e, st) = tokio::join!(read_capped(so, MAX_CHECK_OUTPUT), read_capped(se, MAX_CHECK_OUTPUT), child.wait());
        st.map(|status| (status, o, e))
    };
    let stop = || async {
        if let Some(k) = &app.cfg.kill {
            let _ = tokio::process::Command::new(&k[0]).args(&k[1..]).arg(jid).status().await;
        }
        if let Some(p) = pid {
            unsafe { libc::killpg(p, libc::SIGKILL) };
        }
    };
    let out = tokio::select! {
        o = run => Some(o),
        _ = tokio::time::sleep(timeout) => { stop().await; None }
        _ = cancel => { stop().await; return json!({"verdict": null, "reason": "cancelled"}); }
    };
    let elapsed = t0.elapsed().as_millis() as i64;
    let mut v = match out {
        None => json!({"verdict": "fault", "reason": format!("timeout: over {} s", timeout.as_secs()),
                       "timed_out": true, "timeout_s": timeout.as_secs(), "timeout_phase": "job"}),
        Some(Err(e)) => json!({"verdict": "fault", "reason": format!("server: checker failed: {e}")}),
        Some(Ok((status, stdout, stderr))) => {
            let stdout = String::from_utf8_lossy(&stdout);
            let parsed = stdout.lines().rev().find(|l| !l.trim().is_empty()).and_then(|l| serde_json::from_str::<Value>(l).ok());
            // A checker that ended without a verdict or by a signal (SIGKILL, the OOM killer) never ran its exit trap:
            // its work dir and content-addressed copy hold the submitted file. The kill command removes them before
            // the result is final (review r6, 8); it only cleans up when the process is gone.
            if !status.success() || !parsed.as_ref().is_some_and(|v| v.get("verdict").is_some()) {
                if let Some(k) = &app.cfg.kill {
                    let _ = tokio::process::Command::new(&k[0]).args(&k[1..]).arg(jid).status().await;
                }
            }
            match parsed {
                Some(v) if v.get("verdict").is_some() => v,
                _ => {
                    let err = String::from_utf8_lossy(&stderr);
                    let tail: String = err.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
                    json!({"verdict": "fault", "reason": format!("checker printed no verdict (exit {:?})", status.code()),
                           "log": tail})
                }
            }
        }
    };
    if let Some(log) = v.get("log").and_then(Value::as_str) {
        if log.len() > LOG_KEEP {
            let cut = log.char_indices().map(|(i, _)| i).find(|&i| i >= log.len() - LOG_KEEP).unwrap_or(0);
            v["log"] = json!(&log[cut..]);
        }
    }
    v["elapsed_ms"] = json!(elapsed);
    v
}

/// Reads `r` to its end, keeping at most `cap` bytes (the first ones).
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R, cap: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return buf,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
}

/// Called only within record_result's transaction, after finalization supplied its finished timestamp.
fn issue_receipt(app: &App, c: &Connection, jid: &str, result: &mut Value) -> rusqlite::Result<()> {
    let Some(signer) = &app.cfg.receipts else { return Ok(()); };
    let (owner, skip, mut record) = c.query_row(
        "SELECT j.*, b.key_id AS owner, b.skip_checks, b.client_batch_id
         FROM jobs j JOIN batches b ON b.id=j.batch_id WHERE j.id=?1", [jid], |r| {
            Ok((r.get::<_, String>("owner")?, r.get::<_, Option<String>>("skip_checks")?, json!({
                "job_id": r.get::<_, String>("id")?, "batch_id": r.get::<_, String>("batch_id")?,
                "client_batch_id": r.get::<_, Option<String>>("client_batch_id")?,
                "path": r.get::<_, String>("path")?, "sha256": r.get::<_, Option<String>>("content_sha256")?,
                "bytes": r.get::<_, Option<i64>>("content_bytes")?, "attempt": r.get::<_, i64>("attempts")?,
                "issued": r.get::<_, i64>("finished")?
            })))
        })?;
    let checks_ok = result["checks"].is_null() || result["checks"].as_array()
        .is_some_and(|a| a.iter().all(Value::is_string));
    let prereqs_ok = result["prereqs"].is_null() || result["prereqs"].as_array().is_some_and(|a| a.iter().all(|p| {
        p.as_object().is_some_and(|o| o.len() == 3 && ["module", "path", "blob"].iter()
            .all(|k| o.get(*k).is_some_and(Value::is_string)))
    }));
    let reason = if app.cfg.shadow_keys.contains(&owner) || skip.as_deref().is_some_and(|s| !s.is_empty())
        || result["shadow"] == true || result["parity"] == "shadow" {
        Some("shadow")
    } else if !matches!(result["verdict"].as_str(), Some("accepted" | "rejected")) {
        Some("verdict")
    } else if !is_hex(&result["env_commit"], 40) {
        Some("env_commit")
    } else if !is_hex(&result["content_sha256"], 64) || !is_hex(&record["sha256"], 64)
        || record["bytes"].as_i64().is_none_or(|n| n < 0) {
        Some("content")
    } else if !result["git_blob"].is_null() && !is_hex(&result["git_blob"], 40) {
        Some("git_blob")
    } else if !prereqs_ok { Some("prereqs")
    } else if !checks_ok { Some("checks")
    } else { None };
    if let Some(reason) = reason {
        result["receipt_skipped"] = json!(reason);
        return Ok(());
    }
    for name in ["git_blob", "env_commit", "snapshot_commit", "prereqs", "lts_check_commit", "toolchain",
        "engine", "leanfast_release", "checker_sha256", "parity", "checks", "verdict", "failed_check"] {
        record[name] = result[name].clone(); // Absent checker metadata stays null.
    }
    // Scalar metadata must be strings or null; reject unexpected objects/arrays rather than signing file text.
    if ["snapshot_commit", "lts_check_commit", "toolchain", "engine", "leanfast_release", "checker_sha256",
        "parity", "failed_check"].iter().any(|k| !record[*k].is_null() && !record[*k].is_string())
        || !receipt_integer_numbers(&record) {
        result["receipt_skipped"] = json!("metadata");
        return Ok(());
    }
    record["v"] = json!(1);
    record["alg"] = json!("ed25519");
    record["key_id"] = json!(signer.key_id);
    record["expires"] = json!(record["issued"].as_i64().unwrap().saturating_add(app.cfg.receipt_ttl_s));
    c.execute("INSERT INTO receipts(job_id, key_id, owner, record, sig, created) VALUES(?1,?2,?3,'','',?4)",
        params![jid, signer.key_id, owner, record["issued"].as_i64().unwrap()])?;
    let seq = c.last_insert_rowid();
    record["seq"] = json!(seq);
    // serde_json must use its default BTreeMap: see receipt_canonical_key_order below.
    let record = serde_json::to_string(&record).expect("receipt JSON");
    let sig = B64.encode(signer.key.sign(record.as_bytes()).to_bytes());
    c.execute("UPDATE receipts SET record=?2, sig=?3 WHERE seq=?1", params![seq, record, sig])?;
    result["receipt"] = json!({"record": record, "sig": sig, "key_id": signer.key_id, "seq": seq});
    Ok(())
}

/// Records a try's result: the job's row, its event, a first_ok win (cancelling the others) and the batch's end, all
/// in one transaction, so a crash never leaves a finished job without its event or an open batch with no open jobs.
/// Nothing is recorded when the job is no longer running (cancelled meanwhile: that was recorded then).
fn record_result(app: &App, c: &mut Connection, job: &Claimed, mut result: Value) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    let (jid, bid) = (&job.jid, &job.bid);
    let state: String = tx.query_row("SELECT state FROM jobs WHERE id=?1", [jid], |r| r.get(0))?;
    if state != "running" {
        return Ok(());
    }
    // Only this gateway may attach a receipt, including when signing is disabled.
    if let Some(o) = result.as_object_mut() {
        o.remove("receipt");
        o.remove("receipt_skipped");
    }
    result["attempt"] = json!(job.attempt);
    let verdict = result["verdict"].as_str().unwrap_or("fault").to_owned();
    let good = verdict == "accepted" || verdict == "rejected";
    let new_state = if good { "done" } else { "failed" };
    shadow_mark(&job.skip, &mut result);
    finalize_job(&tx, jid, new_state, &result)?;
    issue_receipt(app, &tx, jid, &mut result)?;
    tx.execute("UPDATE jobs SET result=?2 WHERE id=?1", params![jid, result.to_string()])?;
    let data = json!({"job_id": jid, "id": job.client_id, "path": job.path, "state": new_state, "result": result});
    add_event(&tx, bid, if good { "job.done" } else { "job.failed" }, data)?;
    let mode: String = tx.query_row("SELECT mode FROM batches WHERE id=?1", [bid], |r| r.get(0))?;
    if mode == "first_ok" && verdict == "accepted" {
        let first = tx.execute("UPDATE batches SET winner=?2 WHERE id=?1 AND winner IS NULL", params![bid, jid])?;
        if first == 1 {
            cancel_jobs(app, &tx, bid, Some(jid))?;
        }
    }
    maybe_finish_batch(&tx, bid)?;
    tx.commit()?;
    // retention: the WAL still holds the page images with the content; truncate it now
    truncate_wal(c);
    Ok(())
}

async fn worker(app: Shared, n: usize) {
    loop {
        let bell = app.queue_bell.notified();
        tokio::pin!(bell);
        bell.as_mut().enable();
        let a = app.clone();
        let next = tokio::task::spawn_blocking(move || claim(&a)).await;
        let Ok(Ok(Some(mut job))) = next else {
            if let Ok(Err(e)) = next {
                eprintln!("worker {n}: claim failed: {e}");
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), bell).await;
            continue;
        };
        let (tx, rx) = oneshot::channel();
        app.cancels.lock().unwrap().insert(job.jid.clone(), tx);
        // cancelled between claim and here: its cancel found no channel, so do not start it
        let still: Option<String> = {
            let c = app.db.lock().unwrap();
            c.query_row("SELECT state FROM jobs WHERE id=?1", [&job.jid], |r| r.get(0)).optional().unwrap_or(None)
        };
        if still.as_deref() != Some("running") {
            app.cancels.lock().unwrap().remove(&job.jid);
            continue;
        }
        eprintln!(
            "worker {n}: {} {} ({}, cap {} s, attempt {})",
            job.jid,
            job.path,
            job.bid,
            job.timeout.as_secs(),
            job.attempt
        );
        let mut result = run_check(&app, &job, rx).await;
        app.cancels.lock().unwrap().remove(&job.jid);
        // retention: the result names the content's sha256; our copy of the content goes now
        result["content_sha256"] = json!(sha256_hex(&job.content));
        job.content = Vec::new();
        let a = app.clone();
        let res = tokio::task::spawn_blocking(move || {
            let mut c = a.db.lock().unwrap();
            record_result(&a, &mut c, &job, result)
        })
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("worker {n}: recording failed: {e}"),
            Err(e) => eprintln!("worker {n}: recording panicked: {e}"),
        }
        app.event_bell.notify_waiters();
        app.outbox_bell.notify_waiters();
    }
}

// ---------- webhooks ----------
/// A webhook may only go to a public address (no loopback, private, link-local or metadata targets).
async fn public_target(url: &str) -> Result<(), String> {
    let u = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if u.scheme() != "https" {
        return Err("not https".into());
    }
    let host = u.host_str().ok_or("no host")?.to_owned();
    let port = u.port_or_known_default().unwrap_or(443);
    let addrs: Vec<std::net::SocketAddr> =
        tokio::net::lookup_host((host.as_str(), port)).await.map_err(|e| e.to_string())?.collect();
    if addrs.is_empty() {
        return Err("no address".into());
    }
    for a in addrs {
        let bad = match a.ip() {
            std::net::IpAddr::V4(v) => {
                v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified() || v.is_broadcast()
                    || v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])
            }
            std::net::IpAddr::V6(v) => {
                v.is_loopback() || v.is_unspecified() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
                    || v.to_ipv4_mapped().is_some()
            }
        };
        if bad {
            return Err(format!("{host} resolves to a non-public address"));
        }
    }
    Ok(())
}
async fn sender(app: Shared) {
    loop {
        let bell = app.outbox_bell.notified();
        tokio::pin!(bell);
        bell.as_mut().enable();
        let due: Vec<(i64, String, String, i64, i64, String)> = {
            let c = app.db.lock().unwrap();
            let mut st = c
                .prepare(
                    "SELECT o.seq, o.url, o.key_id, o.attempts, o.created, e.body FROM outbox o JOIN events e ON e.seq=o.seq
                     WHERE o.next_at<=?1 ORDER BY o.seq LIMIT 64",
                )
                .unwrap();
            st.query_map([now_s()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                .map(|it| it.filter_map(Result::ok).collect())
                .unwrap_or_default()
        };
        let mut tasks = tokio::task::JoinSet::new();
        for (seq, url, key, attempts, created, body) in due {
            let app = app.clone();
            tasks.spawn(async move {
                let secret = app.keys.get(&key).cloned().unwrap_or_default();
                let ts = now_s().to_string();
                let path = reqwest::Url::parse(&url)
                    .map(|u| match u.query() {
                        Some(q) => format!("{}?{}", u.path(), q),
                        None => u.path().to_owned(),
                    })
                    .unwrap_or_default();
                let sig = sign(&secret, &ts, "POST", &path, body.as_bytes());
                if let Err(why) = public_target(&url).await {
                    eprintln!("callback {seq}: refused: {why}");
                    let c = app.db.lock().unwrap();
                    let _ = c.execute("DELETE FROM outbox WHERE seq=?1", [seq]);
                    return;
                }
                let r = app
                    .http
                    .post(&url)
                    .header("content-type", "application/json")
                    .header("x-lf-key", &key)
                    .header("x-lf-timestamp", &ts)
                    .header("x-lf-signature", sig)
                    .body(body)
                    .send()
                    .await;
                let err = match r {
                    Ok(resp) if resp.status().is_success() => None,
                    Ok(resp) => Some(format!("HTTP {}", resp.status())),
                    Err(e) => Some(e.to_string()),
                };
                let c = app.db.lock().unwrap();
                match err {
                    None => {
                        let _ = c.execute("DELETE FROM outbox WHERE seq=?1", [seq]);
                    }
                    Some(_) if now_s() - created > CALLBACK_GIVE_UP_S => {
                        eprintln!("callback {seq}: given up after 24 h");
                        let _ = c.execute("DELETE FROM outbox WHERE seq=?1", [seq]);
                    }
                    Some(e) => {
                        let backoff = (5i64 << attempts.min(10)).min(3600);
                        let _ = c.execute(
                            "UPDATE outbox SET attempts=attempts+1, next_at=?2, last_error=?3 WHERE seq=?1",
                            params![seq, now_s() + backoff, e],
                        );
                    }
                }
            });
        }
        while tasks.join_next().await.is_some() {}
        let _ = tokio::time::timeout(Duration::from_secs(5), bell).await;
    }
}

// ---------- housekeeping ----------
async fn janitor(app: Shared) {
    let mut last_purge: Option<Instant> = None;
    let mut last_wal = Instant::now();
    loop {
        if last_purge.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            let c = app.db.lock().unwrap();
            let cut = now_s() - KEEP_DAYS * 86400;
            let _ = c.execute("DELETE FROM outbox WHERE seq IN (SELECT seq FROM events WHERE created<?1)", [cut]);
            let _ = c.execute("DELETE FROM events WHERE created<?1", [cut]);
            let _ = c.execute("DELETE FROM batches WHERE state='done' AND created<?1", [cut]);
            let receipt_cut = now_s().saturating_sub(app.cfg.receipt_keep_days.saturating_mul(86400));
            let _ = c.execute("DELETE FROM receipts WHERE created<?1", [receipt_cut]);
            last_purge = Some(Instant::now());
        }
        let a = app.clone();
        match tokio::task::spawn_blocking(move || expire_leases(&a)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(_)) => {
                app.event_bell.notify_waiters();
                app.outbox_bell.notify_waiters();
            }
            Ok(Err(e)) => eprintln!("janitor: lease check failed: {e}"),
            Err(e) => eprintln!("janitor: lease check panicked: {e}"),
        }
        // the WAL keeps page images (queued content among them) until it is truncated: every minute
        if last_wal.elapsed() >= WAL_TRUNCATE_EVERY {
            let c = app.db.lock().unwrap();
            truncate_wal(&c);
            last_wal = Instant::now();
        }
        tokio::time::sleep(LEASE_CHECK_EVERY).await;
    }
}

fn new_app(mut cfg: Cfg, keys: HashMap<String, Vec<u8>>, db: Connection) -> Shared {
    cfg.try_timeout = cfg.try_timeout.min(cfg.timeout);
    Arc::new(App {
        keys,
        db: Mutex::new(db),
        queue_bell: Notify::new(),
        event_bell: Notify::new(),
        outbox_bell: Notify::new(),
        seen_sigs: Mutex::new((HashSet::new(), Default::default())),
        cancels: Mutex::new(HashMap::new()),
        http: reqwest::Client::builder().timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).build().unwrap(),
        cfg,
    })
}

fn load_keys(path: &std::path::Path) -> HashMap<String, Vec<u8>> {
    let s = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read keys {}: {e}", path.display()));
    let m: HashMap<String, String> = serde_json::from_str(&s).expect("keys: {\"key id\": \"hex secret\"}");
    m.into_iter().map(|(k, v)| (k, hex::decode(v.trim()).expect("secret must be hex"))).collect()
}

#[tokio::main]
async fn main() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let data = PathBuf::from(env("LTS_DATA", "./data"));
    std::fs::create_dir_all(data.join("work")).expect("data dir");
    let keys = load_keys(&PathBuf::from(env("LTS_KEYS", &data.join("keys.json").to_string_lossy())));
    let cfg = Cfg {
        check: env("LTS_CHECK", "./lts-check").split_whitespace().map(str::to_owned).collect(),
        kill: std::env::var("LTS_KILL").ok().map(|k| k.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).filter(|k| !k.is_empty()),
        workers: env("LTS_WORKERS", "4").parse().expect("LTS_WORKERS"),
        timeout: Duration::from_secs(env("LTS_TIMEOUT_S", "3600").parse().expect("LTS_TIMEOUT_S")),
        try_timeout: Duration::from_secs(env("LTS_TRY_TIMEOUT_S", "1800").parse().expect("LTS_TRY_TIMEOUT_S")),
        max_queued: env("LTS_MAX_QUEUED", "20000").parse().expect("LTS_MAX_QUEUED"),
        max_queued_all: env("LTS_MAX_QUEUED_ALL", "120").parse().expect("LTS_MAX_QUEUED_ALL"),
        key_limits: parse_key_limits(&env("LTS_KEY_LIMITS", "")),
        read_grants: parse_read_grants(&env("LTS_READ_GRANTS", "")),
        key_max_try: parse_key_max_try(&env("LTS_KEY_MAX_TRY_S", "")),
        shadow_keys: env("LTS_SHADOW_KEYS", "").split(',').map(str::trim).filter(|k| !k.is_empty()).map(str::to_owned).collect(),
        receipts: ReceiptSigner::load(receipt_key_path(|k| std::env::var(k).ok()).as_deref(), &env("LTS_RECEIPT_OLD_PUBKEYS", "")),
        receipt_ttl_s: env("LTS_RECEIPT_TTL_S", "7776000").parse::<i64>().ok().filter(|n| *n > 0).unwrap_or(7776000),
        receipt_keep_days: env("LTS_RECEIPT_KEEP_DAYS", "90").parse::<i64>().ok().filter(|n| *n > 0).unwrap_or(90),
        data: data.clone(),
    };
    let db = open_db_with(&data.join("lts.db"), cfg.kill.as_deref()).expect("database");
    let app = new_app(cfg, keys, db);
    for n in 0..app.cfg.workers {
        tokio::spawn(worker(app.clone(), n));
    }
    tokio::spawn(sender(app.clone()));
    tokio::spawn(janitor(app.clone()));
    let router = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/receipt-key", get(get_receipt_key))
        .route("/v1/receipts/{seq}", get(get_receipt))
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/batches", post(post_batch))
        .route("/v1/batches/{id}", get(get_batch).delete(delete_batch))
        .route("/v1/batches/{id}/events", get(get_events))
        .route("/v1/batches/{id}/renew", post(post_renew))
        .route("/v1/events", get(get_key_events))
        .route("/v1/jobs/{id}", get(get_job).delete(delete_job))
        .route("/v1/capacity", get(get_capacity))
        .route("/v1/check", post(post_check))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(app.clone());
    let listen = env("LTS_LISTEN", "127.0.0.1:8080");
    let l = tokio::net::TcpListener::bind(&listen).await.expect("listen");
    eprintln!(
        "lts-api {} on {listen}, {} workers, try timeout {} s (max {} s), check {}",
        env!("CARGO_PKG_VERSION"),
        app.cfg.workers,
        app.cfg.try_timeout.as_secs(),
        app.cfg.timeout.as_secs(),
        app.cfg.check.join(" ")
    );
    axum::serve(l, router).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("lts-api-test-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A stub checker: logs the path it got, sleeps 3 s for paths containing "slow", echoes its meta in the verdict.
    fn stub_check(dir: &std::path::Path) -> (PathBuf, PathBuf) {
        let log = dir.join("order.log");
        let script = dir.join("check.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\np=$(printf '%s' \"$1\" | sed 's/.*\"path\":\"\\([^\"]*\\)\".*/\\1/')\n\
                 echo \"$p\" >> {log}\ncase \"$p\" in *slow*) sleep 3;; esac\n\
                 echo '{{\"verdict\":\"accepted\",\"meta\":'\"$1\"'}}'\n",
                log = log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, log)
    }

    fn app_with(dir: &std::path::Path, workers: usize, timeout_s: u64, try_s: u64) -> Shared {
        let (script, _) = stub_check(dir);
        let cfg = Cfg {
            data: dir.to_owned(),
            check: vec![script.to_string_lossy().into_owned()],
            kill: None,
            workers,
            timeout: Duration::from_secs(timeout_s),
            try_timeout: Duration::from_secs(try_s),
            max_queued: 1000,
            max_queued_all: 1000,
            shadow_keys: ["shadow".to_owned()].into_iter().collect(),
            key_limits: parse_key_limits("rented:3:4"),
            read_grants: parse_read_grants("hosted:rented"),
            key_max_try: parse_key_max_try("rented:100, bad, x:5"),
            receipts: None,
            receipt_ttl_s: 7776000,
            receipt_keep_days: 90,
        };
        new_app(cfg, HashMap::new(), open_db(&dir.join("lts.db")).unwrap())
    }

    fn file(path: &str, order: Option<i64>) -> FileIn {
        FileIn { id: Some(path.into()), path: path.into(), content: "theorem x : True := trivial".into(), order }
    }

    fn batch(files: Vec<FileIn>) -> BatchIn {
        BatchIn {
            oma_commit: None,
            files,
            callback_url: None,
            mode: None,
            order: None,
            try_timeout_s: None,
            client_batch_id: None,
            lease_s: None,
            skip_checks: None,
        }
    }

    fn receipt_app(dir: &std::path::Path) -> Shared {
        let mut app = app_with(dir, 1, 3600, 1800);
        let seed_file = dir.join("receipt-test-seed");
        std::fs::write(&seed_file, [7u8; 32]).unwrap();
        // Exercise the LTS_RECEIPT_KEY_FILE override without mutating process-global env in parallel tests.
        let path = receipt_key_path(|k| match k {
            "LTS_RECEIPT_KEY_FILE" => Some(seed_file.to_string_lossy().into_owned()),
            "CREDENTIALS_DIRECTORY" => Some(dir.join("unused-credentials").to_string_lossy().into_owned()),
            _ => None,
        }).unwrap();
        assert_eq!(path, seed_file);
        let a = Arc::get_mut(&mut app).unwrap();
        a.cfg.receipts = ReceiptSigner::load(Some(&path), "");
        for reader in ["rented", "hosted", "stranger"] {
            a.keys.insert(reader.into(), format!("receipt-test-{reader}").into_bytes());
        }
        app
    }

    fn receipt_result() -> Value {
        json!({"verdict": "accepted", "env_commit": "a".repeat(40), "git_blob": "b".repeat(40),
            "content_sha256": sha256_hex(b"theorem x : True := trivial"),
            "prereqs": [{"module": "OMAStatements.S_example", "path": "statements/example.lean", "blob": "c".repeat(40)}],
            "checks": ["shortest", "lint", "compile", "guard", "axioms"], "parity": "reviewed",
            "toolchain": "lean-4.33.1-819816b2", "engine": "leanfast"})
    }

    #[test]
    fn receipt_canonical_key_order() {
        // Must fail if serde_json's preserve_order feature is enabled, even transitively.
        let mut obj = serde_json::Map::new();
        obj.insert("z".into(), json!(1));
        obj.insert("a".into(), json!({"z": 2, "a": 3}));
        assert_eq!(serde_json::to_string(&Value::Object(obj)).unwrap(), r#"{"a":{"a":3,"z":2},"z":1}"#);
    }

    #[test]
    fn receipt_signature_bytes_sequence_and_purge() {
        let dir = tmpdir();
        let app = receipt_app(&dir);
        let mut b = batch(files(2, "receipt"));
        b.client_batch_id = Some("receipt-batch".into());
        let (batch, _) = create_batch(&app, "rented", b).unwrap_or_else(|_| panic!());
        let mut previous = 0;
        let mut saved = Vec::new();
        for verdict in ["accepted", "rejected"] {
            let job = claimed(&app);
            let mut result = receipt_result();
            result["verdict"] = json!(verdict);
            // A checker-supplied content hash cannot replace the authoritative saved job hash.
            result["content_sha256"] = json!("f".repeat(64));
            record_result(&app, &mut app.db.lock().unwrap(), &job, result).unwrap();
            let (_, result) = result_of(&app, &job.jid);
            let receipt = result["receipt"].clone();
            let seq = receipt["seq"].as_i64().unwrap();
            assert!(seq > previous);
            previous = seq;
            let record = receipt["record"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(record).unwrap();
            let signature = ed25519_dalek::Signature::from_slice(&B64.decode(receipt["sig"].as_str().unwrap()).unwrap()).unwrap();
            let verifying: VerifyingKey = app.cfg.receipts.as_ref().unwrap().key.verifying_key();
            verifying.verify_strict(record.as_bytes(), &signature).unwrap();
            let mut tampered = record.as_bytes().to_vec();
            tampered[0] ^= 1;
            assert!(verifying.verify_strict(&tampered, &signature).is_err());
            assert_eq!(parsed["sha256"], json!(sha256_hex(&job.content)));
            assert_eq!(parsed["bytes"], json!(job.content.len()));
            assert_eq!(parsed["client_batch_id"], json!("receipt-batch"));
            assert_eq!(parsed["attempt"], json!(job.attempt));
            assert_eq!(parsed["expires"].as_i64().unwrap() - parsed["issued"].as_i64().unwrap(), 7776000);
            assert_eq!(parsed["lts_check_commit"], Value::Null);
            assert_eq!(parsed["snapshot_commit"], Value::Null);
            assert!(receipt_integer_numbers(&parsed));
            let c = app.db.lock().unwrap();
            let finished: i64 = c.query_row("SELECT finished FROM jobs WHERE id=?1", [&job.jid], |r| r.get(0)).unwrap();
            assert_eq!(parsed["issued"], json!(finished));
            for _ in 0..2 {
                let reread = c.query_row("SELECT * FROM jobs WHERE id=?1", [&job.jid], job_json).unwrap();
                assert_eq!(reread["result"]["receipt"], receipt);
                let fetched = receipt_view(&app, &c, "rented", seq).unwrap_or_else(|_| panic!());
                assert_eq!(fetched["record"], receipt["record"]);
                assert_eq!(fetched["sig"], receipt["sig"]);
            }
            assert!(receipt_view(&app, &c, "hosted", seq).is_ok());
            assert_eq!(receipt_view(&app, &c, "stranger", seq).err().unwrap().status, StatusCode::NOT_FOUND);
            saved.push((seq, receipt));
        }
        let c = app.db.lock().unwrap();
        c.execute("DELETE FROM batches WHERE id=?1", [batch["batch_id"].as_str().unwrap()]).unwrap();
        for (seq, receipt) in saved {
            let fetched = receipt_view(&app, &c, "hosted", seq).unwrap_or_else(|_| panic!());
            assert_eq!(fetched["record"], receipt["record"]);
            assert_eq!(fetched["sig"], receipt["sig"]);
        }
    }

    #[test]
    fn receipt_skips_shadow_fault_and_invalid_metadata() {
        let dir = tmpdir();
        let app = receipt_app(&dir);
        let cases = [
            ("shadow", None, receipt_result(), "shadow"),
            ("shadow", Some(vec!["shortest".to_owned()]), receipt_result(), "shadow"),
            ("k", None, json!({"verdict": "fault"}), "verdict"),
            ("k", None, json!({"verdict": "accepted"}), "env_commit"),
            ("k", None, { let mut r = receipt_result(); r.as_object_mut().unwrap().remove("content_sha256"); r }, "content"),
            ("k", None, { let mut r = receipt_result(); r["git_blob"] = json!("bad"); r }, "git_blob"),
            ("k", None, { let mut r = receipt_result(); r["prereqs"] = json!([{"module": 7}]); r }, "prereqs"),
            ("k", None, { let mut r = receipt_result(); r["checks"] = json!([7]); r }, "checks"),
            ("k", None, { let mut r = receipt_result(); r["engine"] = json!(1.5); r }, "metadata"),
        ];
        for (i, (owner, skip, mut result, reason)) in cases.into_iter().enumerate() {
            let mut b = batch(files(1, &format!("skip{i}")));
            b.skip_checks = skip;
            create_batch(&app, owner, b).unwrap_or_else(|_| panic!());
            let job = claimed(&app);
            result["receipt"] = json!({"record": "forged"});
            record_result(&app, &mut app.db.lock().unwrap(), &job, result).unwrap();
            let (_, stored) = result_of(&app, &job.jid);
            assert!(stored.get("receipt").is_none());
            assert_eq!(stored["receipt_skipped"], json!(reason));
        }
        let n: i64 = app.db.lock().unwrap().query_row("SELECT count(*) FROM receipts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        // Missing optional checker fields become null; they are never invented.
        create_batch(&app, "k", batch(files(1, "missing"))).unwrap_or_else(|_| panic!());
        let job = claimed(&app);
        record_result(&app, &mut app.db.lock().unwrap(), &job,
            json!({"verdict": "accepted", "env_commit": "a".repeat(40),
                "content_sha256": sha256_hex(b"theorem x : True := trivial")})).unwrap();
        let (_, stored) = result_of(&app, &job.jid);
        let record: Value = serde_json::from_str(stored["receipt"]["record"].as_str().unwrap()).unwrap();
        for name in ["git_blob", "prereqs", "checks", "toolchain", "leanfast_release"] {
            assert_eq!(record[name], Value::Null);
        }
    }

    #[test]
    fn receipt_transaction_rolls_back_with_result_event() {
        let dir = tmpdir();
        let app = receipt_app(&dir);
        create_batch(&app, "k", batch(files(1, "atomic-receipt"))).unwrap_or_else(|_| panic!());
        let job = claimed(&app);
        app.db.lock().unwrap().execute_batch(
            "CREATE TRIGGER receipt_fail_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'test'); END;"
        ).unwrap();
        assert!(record_result(&app, &mut app.db.lock().unwrap(), &job, receipt_result()).is_err());
        let c = app.db.lock().unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM receipts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        let state: String = c.query_row("SELECT state FROM jobs WHERE id=?1", [&job.jid], |r| r.get(0)).unwrap();
        assert_eq!(state, "running");
    }

    #[tokio::test]
    async fn receipt_routes_and_public_key_shape() {
        use tower::ServiceExt;
        let dir = tmpdir();
        let app = receipt_app(&dir);
        let router = Router::new().route("/v1/receipt-key", get(get_receipt_key))
            .route("/v1/receipts/{seq}", get(get_receipt))
            .route("/v1/jobs/{id}", get(get_job)).with_state(app.clone());
        let response = router.clone().oneshot(axum::http::Request::get("/v1/receipt-key")
            .body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["alg"], json!("ed25519"));
        assert_eq!(value["current"], value["keys"][0]["key_id"]);
        assert_eq!(B64.decode(value["keys"][0]["pub_b64"].as_str().unwrap()).unwrap().len(), 32);
        create_batch(&app, "rented", batch(files(1, "http-receipt"))).unwrap_or_else(|_| panic!());
        let job = claimed(&app);
        record_result(&app, &mut app.db.lock().unwrap(), &job, receipt_result()).unwrap();
        let (_, stored) = result_of(&app, &job.jid);
        let path = format!("/v1/receipts/{}", stored["receipt"]["seq"]);
        let response = router.clone().oneshot(axum::http::Request::get(&path)
            .body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        // Each distinct signed reader request follows exactly GET /v1/jobs authentication.
        for (reader, status) in [("rented", StatusCode::OK), ("hosted", StatusCode::OK), ("stranger", StatusCode::NOT_FOUND)] {
            let ts = now_s().to_string();
            let signature = sign(&app.keys[reader], &ts, "GET", &path, b"");
            let response = router.clone().oneshot(axum::http::Request::get(&path)
                .header("x-lf-key", reader).header("x-lf-timestamp", ts).header("x-lf-signature", signature)
                .body(axum::body::Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), status);
        }
        for offset in [1, 2] {
            let path = format!("/v1/jobs/{}", job.jid);
            let ts = (now_s() + offset).to_string();
            let signature = sign(&app.keys["rented"], &ts, "GET", &path, b"");
            let response = router.clone().oneshot(axum::http::Request::get(&path)
                .header("x-lf-key", "rented").header("x-lf-timestamp", ts).header("x-lf-signature", signature)
                .body(axum::body::Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let value: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
            assert_eq!(value["result"]["receipt"], stored["receipt"]);
        }
        let off = app_with(&tmpdir(), 1, 3600, 1800);
        let response = get_receipt_key(State(off)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let value: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value, json!({"error": "receipts off"}));
    }

    #[test]
    fn receipt_key_loading_and_rotation() {
        let dir = tmpdir();
        assert!(ReceiptSigner::load(None, "").is_none());
        assert!(ReceiptSigner::load(Some(&dir.join("absent")), "").is_none());
        let path = dir.join("receipt-test-seed");
        std::fs::write(&path, [1u8; 31]).unwrap();
        assert!(ReceiptSigner::load(Some(&path), "").is_none());
        std::fs::write(&path, [1u8; 32]).unwrap();
        let old = SigningKey::from_bytes(&[2u8; 32]).verifying_key().to_bytes();
        let old_id = sha256_hex(&old)[..16].to_owned();
        let entry = format!("{old_id}:{}", B64.encode(old));
        let signer = ReceiptSigner::load(Some(&path), &format!("{entry},{entry},bad:bad")).unwrap();
        assert_eq!(signer.public_keys.len(), 2);
        assert_eq!(signer.public_keys[1]["key_id"], json!(old_id));
        assert_eq!(receipt_key_path(|k| (k == "CREDENTIALS_DIRECTORY").then(|| "/credentials".to_owned())),
            Some(PathBuf::from("/credentials/verdict-key")));
    }

    #[test]
    fn restricted_key_limits() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        // rented: at most 3 open jobs, 4 files a minute; no skip_checks
        assert!(create_batch(&app, "rented", batch(files(4, "a"))).is_err(), "over its open-job cap");
        assert!(create_batch(&app, "rented", batch(files(3, "b"))).is_ok());
        assert!(create_batch(&app, "rented", batch(files(1, "c"))).is_err(), "3 open already");
        // finish them: the open cap frees, the per-minute count does not
        for _ in 0..3 {
            let j = claimed(&app);
            record_result(&app, &mut app.db.lock().unwrap(), &j, json!({"verdict": "accepted"})).unwrap();
        }
        assert!(create_batch(&app, "rented", batch(files(1, "d"))).is_ok(), "4th file this minute");
        assert!(create_batch(&app, "rented", batch(files(1, "e"))).is_err(), "5th file this minute");
        let sk = BatchIn { skip_checks: Some(vec!["shortest".into()]), ..batch(files(1, "f")) };
        assert!(create_batch(&app, "rented", sk).is_err(), "no shadow skip");
        // other keys are unaffected
        assert!(create_batch(&app, "k", batch(files(5, "g"))).is_ok());
        // the rented key's tries are capped (asked 3600 -> 100; default 1800 -> 100); others keep theirs
        let tb = BatchIn { try_timeout_s: Some(3600), ..batch(files(1, "h")) };
        let (r, _) = create_batch(&app, "k", tb).unwrap_or_else(|_| panic!());
        let kb = r["batch_id"].as_str().unwrap().to_owned();
        let c = app.db.lock().unwrap();
        let t: i64 = c.query_row("SELECT try_timeout_s FROM batches WHERE id=?1", [&kb], |r| r.get(0)).unwrap();
        assert_eq!(t, 3600.min(app.cfg.timeout.as_secs() as i64));
        let t: Vec<i64> = c
            .prepare("SELECT try_timeout_s FROM batches WHERE key_id='rented'").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert!(!t.is_empty() && t.iter().all(|&x| x == 100), "{t:?}");
        assert_eq!(parse_key_max_try("rented:100, bad, x:5").len(), 1);
    }

    #[test]
    fn read_grants_and_content_sha() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        // hosted may read rented's batches; nobody else may; grants are one-way
        let (r, _) = create_batch(&app, "rented", batch(files(1, "a"))).unwrap_or_else(|_| panic!());
        let bid = r["batch_id"].as_str().unwrap().to_owned();
        let (r2, _) = create_batch(&app, "hosted", batch(files(1, "b"))).unwrap_or_else(|_| panic!());
        let hbid = r2["batch_id"].as_str().unwrap().to_owned();
        {
            let c = app.db.lock().unwrap();
            assert!(matches!(readable_batch(&app.cfg, &c, "rented", &bid), Ok(true)));
            assert!(matches!(readable_batch(&app.cfg, &c, "hosted", &bid), Ok(false)));
            assert!(readable_batch(&app.cfg, &c, "k", &bid).is_err(), "no grant");
            assert!(readable_batch(&app.cfg, &c, "rented", &hbid).is_err(), "grants are one-way");
            assert!(owned_batch(&c, "hosted", &bid).is_err(), "a grant never allows cancel/renew");
            assert!(renew(&c, "hosted", &bid).is_err());
        }
        let j = claimed(&app);
        record_result(&app, &mut app.db.lock().unwrap(), &j, json!({"verdict": "accepted"})).unwrap();
        let c = app.db.lock().unwrap();
        let v = batch_view(&c, &bid).unwrap_or_else(|_| panic!());
        let want = sha256_hex(b"theorem x : True := trivial");
        assert_eq!(v["jobs"][0]["content_sha256"], json!(want), "kept after retention erased the content");
        assert_eq!(v["jobs"][0]["content_bytes"], json!(27));
        assert_eq!(v["jobs"][0]["result"]["content_sha256"], json!(want));
        drop(c);
        // a result the gateway makes itself (cancel) names it too
        let (r3, _) = create_batch(&app, "rented", batch(files(1, "c"))).unwrap_or_else(|_| panic!());
        let b3 = r3["batch_id"].as_str().unwrap().to_owned();
        {
            let mut c = app.db.lock().unwrap();
            let tx = c.transaction().unwrap();
            cancel_jobs(&app, &tx, &b3, None).unwrap();
            tx.commit().unwrap();
        }
        let c = app.db.lock().unwrap();
        let v3 = batch_view(&c, &b3).unwrap_or_else(|_| panic!());
        assert_eq!(v3["jobs"][0]["state"], json!("cancelled"));
        assert_eq!(v3["jobs"][0]["content_sha256"], json!(want));
        if v3["jobs"][0]["result"].is_object() {
            assert_eq!(v3["jobs"][0]["result"]["content_sha256"], json!(want));
        }
        // capacity: shared room is the same for every key; rented also sees its own caps
        let cr = capacity(&app, &c, "rented").unwrap();
        let ck = capacity(&app, &c, "k").unwrap();
        assert_eq!(cr["room"], ck["room"]);
        assert_eq!(cr["key"]["max_open"], json!(3));
        assert_eq!(cr["key"]["files_per_min"], json!(4));
        assert_eq!(cr["key"]["files_last_min"], json!(2));
        assert_eq!(cr["key"]["room"], json!(2));
        assert_eq!(ck["key"]["files_per_min"], Value::Null);
        assert_eq!(parse_read_grants("h:a+b, bad, :x, y:").get("h"), Some(&vec!["a".to_string(), "b".to_string()]));
        assert_eq!(parse_read_grants("h:a+b, bad, :x, y:").len(), 1);
    }

    #[test]
    fn skip_checks_only_for_shadow_keys() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let mk = |v: &[&str]| BatchIn { skip_checks: Some(v.iter().map(|s| s.to_string()).collect()), ..batch(files(1, "s")) };
        assert!(create_batch(&app, "k", mk(&["shortest"])).is_err(), "a site key may not skip a check");
        assert!(create_batch(&app, "shadow", mk(&["lint"])).is_err(), "only shortest may be skipped");
        assert!(create_batch(&app, "shadow", mk(&["shortest"])).is_ok());
        let job = claimed(&app);
        assert_eq!(job.skip.as_deref(), Some("shortest"));
        // without skip_checks nothing is skipped, shadow key or not
        assert!(create_batch(&app, "k", batch(files(1, "t"))).is_ok());
        assert_eq!(claimed(&app).skip, None);
        // results the gateway makes itself (here a timeout-style fault) carry the shadow fields too, in the job row
        // and in the event
        let (r, _) = create_batch(&app, "shadow", mk(&["shortest"])).unwrap_or_else(|_| panic!());
        let bid = r["batch_id"].as_str().unwrap().to_owned();
        let job = claimed(&app);
        record_result(&app, &mut app.db.lock().unwrap(), &job, json!({"verdict": "fault", "reason": "timeout: over 1 s"})).unwrap();
        let c = app.db.lock().unwrap();
        let stored: String = c.query_row("SELECT result FROM jobs WHERE id=?1", [&job.jid], |r| r.get(0)).unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!((stored["shadow"].clone(), stored["parity"].clone()), (json!(true), json!("shadow")));
        let ev: String = c
            .query_row("SELECT body FROM events WHERE batch_id=?1 AND body LIKE '%job.failed%'", [&bid], |r| r.get(0))
            .unwrap();
        let ev: Value = serde_json::from_str(&ev).unwrap();
        assert_eq!(ev["data"]["result"]["parity"], json!("shadow"));
    }

    fn start_workers(app: &Shared) {
        for n in 0..app.cfg.workers {
            tokio::spawn(worker(app.clone(), n));
        }
    }

    async fn wait_done(app: &Shared, bid: &str) {
        let t0 = Instant::now();
        loop {
            let st: String = {
                let c = app.db.lock().unwrap();
                c.query_row("SELECT state FROM batches WHERE id=?1", [bid], |r| r.get(0)).unwrap()
            };
            if st == "done" {
                return;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "batch {bid} not done");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn result_of(app: &Shared, jid: &str) -> (String, Value) {
        let c = app.db.lock().unwrap();
        c.query_row("SELECT state, result FROM jobs WHERE id=?1", [jid], |r| {
            Ok((r.get::<_, String>(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap()))
        })
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn strict_order_across_batches() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        // submitted first, but a later order key
        let mut a = batch(vec![file("a1.lean", None), file("a2.lean", None), file("a0.lean", Some(5))]);
        a.order = Some(20);
        let (ra, _) = create_batch(&app, "k", a).unwrap_or_else(|_| panic!());
        let mut b = batch(vec![file("b1.lean", None), file("b2.lean", None)]);
        b.order = Some(10);
        let (rb, _) = create_batch(&app, "k2", b).unwrap_or_else(|_| panic!());
        // no order key at all: after every keyed job (arrival time in ms * 1000 is far larger)
        let (rc, _) = create_batch(&app, "k", batch(vec![file("c1.lean", None)])).unwrap_or_else(|_| panic!());
        start_workers(&app);
        for r in [&ra, &rb, &rc] {
            wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        }
        let log = std::fs::read_to_string(dir.join("order.log")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), ["a0.lean", "b1.lean", "b2.lean", "a1.lean", "a2.lean", "c1.lean"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn per_batch_try_timeout() {
        let dir = tmpdir();
        let app = app_with(&dir, 2, 3600, 1800);
        // validation
        let mut bad_t = batch(vec![file("x.lean", None)]);
        bad_t.try_timeout_s = Some(59);
        assert!(create_batch(&app, "k", bad_t).is_err());
        let mut bad_t = batch(vec![file("x.lean", None)]);
        bad_t.try_timeout_s = Some(3601);
        assert!(create_batch(&app, "k", bad_t).is_err());
        let mut ok = batch(vec![file("fast.lean", None)]);
        ok.try_timeout_s = Some(120);
        let (r_ok, _) = create_batch(&app, "k", ok).unwrap_or_else(|_| panic!());
        let (r_def, _) = create_batch(&app, "k", batch(vec![file("fast2.lean", None)])).unwrap_or_else(|_| panic!());
        // the 60 s floor is too long for a test: give one batch a 1 s cap directly
        let (r_slow, _) = create_batch(&app, "k", batch(vec![file("slow.lean", None)])).unwrap_or_else(|_| panic!());
        let slow_bid = r_slow["batch_id"].as_str().unwrap();
        app.db.lock().unwrap().execute("UPDATE batches SET try_timeout_s=1 WHERE id=?1", [slow_bid]).unwrap();
        start_workers(&app);
        for r in [&r_ok, &r_def, &r_slow] {
            wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        }
        let (st, v) = result_of(&app, r_slow["jobs"][0]["job_id"].as_str().unwrap());
        assert_eq!(st, "failed");
        assert_eq!(v["timed_out"], json!(true));
        assert_eq!(v["timeout_s"], json!(1));
        assert_eq!(v["timeout_phase"], json!("job"));
        assert!(v["elapsed_ms"].as_i64().unwrap() < 2500, "{v}");
        let (st, v) = result_of(&app, r_ok["jobs"][0]["job_id"].as_str().unwrap());
        assert_eq!(st, "done");
        assert_eq!(v["meta"]["timeout_s"], json!(120));
        let (_, v) = result_of(&app, r_def["jobs"][0]["job_id"].as_str().unwrap());
        assert_eq!(v["meta"]["timeout_s"], json!(1800));
    }

    #[test]
    fn try_timeout_never_above_global() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 900, 1800);
        assert_eq!(app.cfg.try_timeout, Duration::from_secs(900));
        let mut b = batch(vec![file("x.lean", None)]);
        b.try_timeout_s = Some(3600);
        let (r, _) = create_batch(&app, "k", b).unwrap_or_else(|_| panic!());
        let c = app.db.lock().unwrap();
        let t: i64 = c.query_row("SELECT try_timeout_s FROM batches WHERE id=?1", [r["batch_id"].as_str().unwrap()], |r| r.get(0)).unwrap();
        assert_eq!(t, 900);
    }

    #[test]
    fn idempotent_client_batch_id() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let mk = |id: &str| {
            let mut b = batch(vec![file("p1.lean", None), file("p2.lean", None)]);
            b.client_batch_id = Some(id.into());
            b
        };
        let (first, dup) = create_batch(&app, "k", mk("site:run-1")).unwrap_or_else(|_| panic!());
        assert!(!dup);
        assert!(first.get("duplicate").is_none());
        let (again, dup) = create_batch(&app, "k", mk("site:run-1")).unwrap_or_else(|_| panic!());
        assert!(dup);
        assert_eq!(again["duplicate"], json!(true));
        assert_eq!(again["batch_id"], first["batch_id"]);
        assert_eq!(again["jobs"], first["jobs"]);
        // another key may use the same id
        let (other, dup) = create_batch(&app, "k2", mk("site:run-1")).unwrap_or_else(|_| panic!());
        assert!(!dup);
        assert_ne!(other["batch_id"], first["batch_id"]);
        let n: i64 = app.db.lock().unwrap().query_row("SELECT count(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 4);
        for badid in ["", "has space", &"x".repeat(129), "a/b"] {
            assert!(create_batch(&app, "k", mk(badid)).is_err(), "{badid:?}");
        }
        // a duplicate does not count against the quota (2 jobs of k are open, 2 more would pass the limit of 3)
        let small = {
            let cfg = Cfg { max_queued: 3, ..clone_cfg(&app.cfg) };
            let conn = open_db(&dir.join("lts.db")).unwrap();
            new_app(cfg, HashMap::new(), conn)
        };
        let (_, dup) = create_batch(&small, "k", mk("site:run-1")).unwrap_or_else(|_| panic!());
        assert!(dup);
        assert!(create_batch(&small, "k", mk("site:run-2")).is_err());
    }

    fn clone_cfg(c: &Cfg) -> Cfg {
        Cfg {
            data: c.data.clone(),
            check: c.check.clone(),
            kill: c.kill.clone(),
            workers: c.workers,
            timeout: c.timeout,
            try_timeout: c.try_timeout,
            max_queued: c.max_queued,
            max_queued_all: c.max_queued_all,
            shadow_keys: c.shadow_keys.clone(),
            key_limits: c.key_limits.clone(),
            read_grants: c.read_grants.clone(),
            key_max_try: c.key_max_try.clone(),
            receipts: c.receipts.clone(),
            receipt_ttl_s: c.receipt_ttl_s,
            receipt_keep_days: c.receipt_keep_days,
        }
    }

    #[test]
    fn migrates_old_schema() {
        let dir = tmpdir();
        let path = dir.join("lts.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE batches(
                   id TEXT PRIMARY KEY, key_id TEXT NOT NULL, created INTEGER NOT NULL, oma_commit TEXT NOT NULL,
                   callback_url TEXT, mode TEXT NOT NULL, state TEXT NOT NULL, last_pick INTEGER NOT NULL DEFAULT 0,
                   winner TEXT);
                 CREATE TABLE jobs(
                   id TEXT PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES batches(id) ON DELETE CASCADE, n INTEGER NOT NULL,
                   client_id TEXT NOT NULL, path TEXT NOT NULL, content BLOB NOT NULL, state TEXT NOT NULL,
                   result TEXT, created INTEGER NOT NULL, started INTEGER, finished INTEGER);
                 CREATE INDEX jobs_batch ON jobs(batch_id, state, n);
                 CREATE INDEX jobs_state ON jobs(state);
                 CREATE TABLE events(
                   seq INTEGER PRIMARY KEY AUTOINCREMENT, batch_id TEXT NOT NULL, created INTEGER NOT NULL, body TEXT NOT NULL);
                 CREATE INDEX events_batch ON events(batch_id, seq);
                 CREATE TABLE outbox(
                   seq INTEGER PRIMARY KEY, url TEXT NOT NULL, key_id TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                   next_at INTEGER NOT NULL, created INTEGER NOT NULL, last_error TEXT);
                 INSERT INTO batches VALUES('b_new','k',2000,'','',  'all','open',0,NULL);
                 INSERT INTO batches VALUES('b_old','k',1000,'',NULL,'all','open',0,NULL);
                 INSERT INTO jobs VALUES('j_n0','b_new',0,'0','n0.lean',x'00','queued',NULL,2000,NULL,NULL);
                 INSERT INTO jobs VALUES('j_o0','b_old',0,'0','o0.lean',x'00','running',NULL,1000,1001,NULL);
                 INSERT INTO jobs VALUES('j_o1','b_old',1,'1','o1.lean',x'00','done','{}',1000,1001,1002);",
            )
            .unwrap();
        }
        let dir2 = dir.clone();
        let app = app_with(&dir2, 1, 3600, 1800);
        {
            let c = app.db.lock().unwrap();
            let ord = |j: &str| c.query_row("SELECT ord FROM jobs WHERE id=?1", [j], |r| r.get::<_, Option<i64>>(0)).unwrap();
            assert_eq!(ord("j_n0"), Some(2000 * 1_000_000));
            assert_eq!(ord("j_o0"), Some(1000 * 1_000_000)); // was running: requeued and ordered
            assert_eq!(ord("j_o1"), None); // finished: left alone
            let idx: i64 = c
                .query_row("SELECT count(*) FROM sqlite_master WHERE type='index' AND name IN ('jobs_state_ord','batches_client')", [], |r| r.get(0))
                .unwrap();
            assert_eq!(idx, 2);
        }
        // opening again is a no-op
        drop(open_db(&dir.join("lts.db")).unwrap());
        let first = claim(&app).unwrap().unwrap();
        assert_eq!(first.jid, "j_o0");
        assert_eq!(first.timeout, Duration::from_secs(1800)); // NULL try_timeout_s: the default
        assert_eq!(claim(&app).unwrap().unwrap().jid, "j_n0");
        // a new batch still lands behind the old ones and keeps working
        let (r, _) = create_batch(&app, "k", batch(vec![file("new.lean", None)])).unwrap_or_else(|_| panic!());
        let c = app.db.lock().unwrap();
        assert!(batch_view(&c, r["batch_id"].as_str().unwrap()).is_ok());
        assert!(batch_view(&c, "b_old").is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_wide_events() {
        let dir = tmpdir();
        let app = app_with(&dir, 2, 3600, 1800);
        let (r1, _) = create_batch(&app, "k", batch(vec![file("e1.lean", None)])).unwrap_or_else(|_| panic!());
        let (r2, _) = create_batch(&app, "k", batch(vec![file("e2.lean", None)])).unwrap_or_else(|_| panic!());
        let (r3, _) = create_batch(&app, "other", batch(vec![file("e3.lean", None)])).unwrap_or_else(|_| panic!());
        start_workers(&app);
        for r in [&r1, &r2, &r3] {
            wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        }
        let c = app.db.lock().unwrap();
        let ev = key_events(&c, "k", 0).unwrap();
        assert_eq!(ev.len(), 4); // job.done + batch.done for each of the two batches
        let seqs: Vec<i64> = ev.iter().map(|e| e["event_id"].as_i64().unwrap()).collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));
        let bids: HashSet<&str> = ev.iter().map(|e| e["batch_id"].as_str().unwrap()).collect();
        assert_eq!(bids, HashSet::from([r1["batch_id"].as_str().unwrap(), r2["batch_id"].as_str().unwrap()]));
        assert_eq!(key_events(&c, "k", seqs[1]).unwrap().len(), 2);
        assert_eq!(key_events(&c, "other", 0).unwrap().len(), 2);
        assert!(key_events(&c, "nobody", 0).unwrap().is_empty());
        let cap = capacity(&app, &c, "k").unwrap();
        assert_eq!(cap["workers"], json!(2));
        assert_eq!(cap["free_slots"], json!(2));
        assert_eq!(cap["queued"], json!(0));
        assert_eq!(cap["recent"]["n"], json!(3));
        assert_eq!(cap["oldest_queued_order"], Value::Null);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_single_job() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let (r, _) = create_batch(&app, "k", batch(vec![file("slow1.lean", Some(1)), file("q.lean", Some(2)), file("z.lean", Some(3))]))
            .unwrap_or_else(|_| panic!());
        let bid = r["batch_id"].as_str().unwrap().to_owned();
        let jid = |i: usize| r["jobs"][i]["job_id"].as_str().unwrap().to_owned();
        {
            let c = app.db.lock().unwrap();
            // a stranger cannot cancel it
            assert!(cancel_one(&app, &c, "other", &jid(1)).is_err());
            let cap = capacity(&app, &c, "k").unwrap();
            assert_eq!(cap["queued"], json!(3));
            assert_eq!(cap["oldest_queued_order"], json!(1));
            // queued
            let v = cancel_one(&app, &c, "k", &jid(1)).unwrap_or_else(|_| panic!());
            assert_eq!(v["cancelled"], json!(true));
        }
        start_workers(&app);
        // wait for slow1 to be running, then cancel it
        let t0 = Instant::now();
        while result_state(&app, &jid(0)) != "running" {
            assert!(t0.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let tc = Instant::now();
        {
            let c = app.db.lock().unwrap();
            let v = cancel_one(&app, &c, "k", &jid(0)).unwrap_or_else(|_| panic!());
            assert_eq!(v["cancelled"], json!(true));
        }
        wait_done(&app, &bid).await;
        assert!(tc.elapsed() < Duration::from_secs(2), "the running check was not stopped");
        for i in [0, 1] {
            let (st, v) = result_of(&app, &jid(i));
            assert_eq!(st, "cancelled");
            assert_eq!(v, json!({"verdict": null, "reason": "cancelled"}));
        }
        assert_eq!(result_of(&app, &jid(2)).0, "done");
        let c = app.db.lock().unwrap();
        // finished: nothing to cancel
        let v = cancel_one(&app, &c, "k", &jid(2)).unwrap_or_else(|_| panic!());
        assert_eq!(v["cancelled"], json!(false));
        let ev = key_events(&c, "k", 0).unwrap();
        let kinds: Vec<(String, String)> =
            ev.iter().map(|e| (e["type"].as_str().unwrap().into(), e["data"]["job_id"].as_str().unwrap_or("").into())).collect();
        assert_eq!(
            kinds,
            [
                ("job.failed".into(), jid(1)),
                ("job.failed".into(), jid(0)),
                ("job.done".into(), jid(2)),
                ("batch.done".into(), String::new())
            ]
        );
        assert_eq!(ev[0]["data"]["state"], json!("cancelled"));
        assert_eq!(ev[3]["data"]["states"], json!({"cancelled": 2, "done": 1}));
        let log = std::fs::read_to_string(dir.join("order.log")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), ["slow1.lean", "z.lean"]);
    }

    fn result_state(app: &Shared, jid: &str) -> String {
        app.db.lock().unwrap().query_row("SELECT state FROM jobs WHERE id=?1", [jid], |r| r.get(0)).unwrap()
    }

    fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn with_cfg(app: &Shared, dir: &std::path::Path, f: impl FnOnce(&mut Cfg)) -> Shared {
        let mut cfg = clone_cfg(&app.cfg);
        f(&mut cfg);
        new_app(cfg, HashMap::new(), open_db(&dir.join("lts.db")).unwrap())
    }

    fn files(n: usize, prefix: &str) -> Vec<FileIn> {
        (0..n).map(|i| file(&format!("{prefix}{i}.lean"), None)).collect()
    }

    #[test]
    fn admission_limit_429() {
        let dir = tmpdir();
        let base = app_with(&dir, 2, 3600, 1800);
        let app = with_cfg(&base, &dir, |c| c.max_queued_all = 5);
        let mut first = batch(files(3, "a"));
        first.client_batch_id = Some("run-1".into());
        let (r1, dup) = create_batch(&app, "k", first).unwrap_or_else(|_| panic!());
        assert!(!dup);
        // another key fills the queue to the brim
        create_batch(&app, "k2", batch(files(2, "b"))).unwrap_or_else(|_| panic!());
        // one more job does not fit, whoever sends it
        let e = create_batch(&app, "k2", batch(files(1, "c"))).expect_err("must be refused");
        assert_eq!(e.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(e.body["queued_all"], json!(5));
        assert_eq!(e.body["limit"], json!(5));
        let ra = e.body["retry_after_s"].as_u64().unwrap();
        assert!((15..=600).contains(&ra), "{ra}");
        assert!(e.body["error"].as_str().unwrap().contains("queue full"));
        let resp = e.into_response();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()["retry-after"].to_str().unwrap(), ra.to_string());
        // nothing was inserted by the refused POST
        let n: i64 = app.db.lock().unwrap().query_row("SELECT count(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 5);
        // a repeated client_batch_id still answers with the existing batch
        let mut again = batch(files(3, "a"));
        again.client_batch_id = Some("run-1".into());
        let (r2, dup) = create_batch(&app, "k", again).unwrap_or_else(|_| panic!("duplicate refused when full"));
        assert!(dup);
        assert_eq!(r2["batch_id"], r1["batch_id"]);
        // a batch larger than the limit itself is refused with a hint
        let e = create_batch(&app, "k", batch(files(6, "d"))).err().unwrap();
        assert!(e.body["error"].as_str().unwrap().contains("split"), "{}", e.body);
        {
            let c = app.db.lock().unwrap();
            let cap = capacity(&app, &c, "k").unwrap();
            assert_eq!(cap["limit_queued_all"], json!(5));
            assert_eq!(cap["room"], json!(0));
            // a job that starts running frees room
            c.execute("UPDATE jobs SET state='running' WHERE path='a0.lean'", []).unwrap();
            let cap = capacity(&app, &c, "k").unwrap();
            assert_eq!(cap["room"], json!(1));
            assert_eq!(cap["queued_all"], json!(4));
        }
        create_batch(&app, "k", batch(files(1, "e"))).unwrap_or_else(|_| panic!("room for one"));
        // room never goes negative (limit lowered below what is queued)
        let small = with_cfg(&app, &dir, |c| c.max_queued_all = 2);
        let c = small.db.lock().unwrap();
        assert_eq!(capacity(&small, &c, "k").unwrap()["room"], json!(0));
    }

    #[test]
    fn retry_after_estimate() {
        let dir = tmpdir();
        let app = app_with(&dir, 4, 3600, 1800);
        let c = app.db.lock().unwrap();
        // nothing finished lately: 60 s a job
        assert_eq!(retry_after_s(&app, &c, 2).unwrap(), 30);
        assert_eq!(retry_after_s(&app, &c, 0).unwrap(), 15);
        assert_eq!(retry_after_s(&app, &c, 1000).unwrap(), 600);
        c.execute("INSERT INTO batches(id, key_id, created, oma_commit, mode, state) VALUES('b','k',0,'','all','done')", []).unwrap();
        for (i, d) in [100, 200, 300].iter().enumerate() {
            c.execute(
                "INSERT INTO jobs(id, batch_id, n, client_id, path, content, state, created, started, finished)
                 VALUES(?1,'b',?2,'x','x.lean',x'00','done',0,?3,?4)",
                params![format!("j{i}"), i as i64, now_s() - d, now_s()],
            )
            .unwrap();
        }
        // p50 200 s * 4 queued / 4 workers
        assert_eq!(retry_after_s(&app, &c, 4).unwrap(), 200);
    }

    fn set_touch(app: &Shared, bid: &str, t: i64) {
        app.db.lock().unwrap().execute("UPDATE batches SET last_touch=?2 WHERE id=?1", params![bid, t]).unwrap();
    }
    fn touch_of(app: &Shared, bid: &str) -> Option<i64> {
        app.db.lock().unwrap().query_row("SELECT last_touch FROM batches WHERE id=?1", [bid], |r| r.get(0)).unwrap()
    }

    #[test]
    fn lease_expiry_cancels_queued_jobs() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        for bad_l in [59, 7201] {
            let mut b = batch(files(1, "x"));
            b.lease_s = Some(bad_l);
            assert!(create_batch(&app, "k", b).is_err(), "{bad_l}");
        }
        let mk = |p: &str| {
            let mut b = batch(files(3, p));
            b.lease_s = Some(60);
            b
        };
        let (stale, _) = create_batch(&app, "k", mk("s")).unwrap_or_else(|_| panic!());
        let (fresh, _) = create_batch(&app, "k", mk("f")).unwrap_or_else(|_| panic!());
        let (nolease, _) = create_batch(&app, "k", batch(files(1, "n"))).unwrap_or_else(|_| panic!());
        let (partly, _) = create_batch(&app, "k", mk("p")).unwrap_or_else(|_| panic!());
        let sb = stale["batch_id"].as_str().unwrap();
        let pb = partly["batch_id"].as_str().unwrap();
        let nb = nolease["batch_id"].as_str().unwrap();
        assert!(touch_of(&app, sb).is_some());
        assert!((now_s() - touch_of(&app, sb).unwrap()).abs() <= 2);
        {
            let c = app.db.lock().unwrap();
            let v = batch_view(&c, sb).unwrap_or_else(|_| panic!());
            assert_eq!(v["lease_s"], json!(60));
            assert_eq!(v["lease_until"], json!(touch_of_c(&c, sb) + 60));
            assert_eq!(batch_view(&c, nb).unwrap_or_else(|_| panic!())["lease_until"], Value::Null);
        }
        set_touch(&app, sb, now_s() - 61);
        set_touch(&app, pb, now_s() - 61);
        // a batch without a lease is never expired, however old
        app.db.lock().unwrap().execute("UPDATE batches SET created=0, last_touch=0 WHERE id=?1", [nb]).unwrap();
        // one job of `partly` is running: it is left alone
        let running = partly["jobs"][0]["job_id"].as_str().unwrap();
        app.db.lock().unwrap().execute("UPDATE jobs SET state='running' WHERE id=?1", [running]).unwrap();
        assert_eq!(expire_leases(&app).unwrap(), 3 + 2);
        for i in 0..3 {
            let (st, v) = result_of(&app, stale["jobs"][i]["job_id"].as_str().unwrap());
            assert_eq!(st, "cancelled");
            assert_eq!(v, json!({"verdict": null, "reason": "lease expired"}));
            assert_eq!(result_state(&app, fresh["jobs"][i]["job_id"].as_str().unwrap()), "queued");
        }
        assert_eq!(result_state(&app, running), "running");
        assert_eq!(result_state(&app, nolease["jobs"][0]["job_id"].as_str().unwrap()), "queued");
        let state = |b: &str| -> String {
            app.db.lock().unwrap().query_row("SELECT state FROM batches WHERE id=?1", [b], |r| r.get(0)).unwrap()
        };
        assert_eq!(state(sb), "done");
        assert_eq!(state(pb), "open");
        let c = app.db.lock().unwrap();
        let ev: Vec<Value> = key_events(&c, "k", 0).unwrap();
        let of = |b: &str| ev.iter().filter(|e| e["batch_id"] == json!(b)).map(|e| e["type"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(of(sb), ["job.failed", "job.failed", "job.failed", "batch.done"]);
        assert_eq!(of(pb), ["job.failed", "job.failed"]);
        assert_eq!(ev[0]["data"]["result"]["reason"], json!("lease expired"));
        drop(c);
        // a second pass has nothing left to do
        assert_eq!(expire_leases(&app).unwrap(), 0);
    }

    fn touch_of_c(c: &Connection, bid: &str) -> i64 {
        c.query_row("SELECT last_touch FROM batches WHERE id=?1", [bid], |r| r.get(0)).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lease_touch_and_renew() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let mk = || {
            let mut b = batch(files(1, "t"));
            b.lease_s = Some(120);
            b
        };
        let (a, _) = create_batch(&app, "k", mk()).unwrap_or_else(|_| panic!());
        let (b, _) = create_batch(&app, "k", mk()).unwrap_or_else(|_| panic!());
        let (other, _) = create_batch(&app, "k2", mk()).unwrap_or_else(|_| panic!());
        let (plain, _) = create_batch(&app, "k", batch(files(1, "u"))).unwrap_or_else(|_| panic!());
        let ab = a["batch_id"].as_str().unwrap();
        let bb = b["batch_id"].as_str().unwrap();
        let ob = other["batch_id"].as_str().unwrap();
        let pb = plain["batch_id"].as_str().unwrap();
        let old = now_s() - 100;
        for x in [ab, bb, ob] {
            set_touch(&app, x, old);
        }
        // renew: owner only
        {
            let c = app.db.lock().unwrap();
            assert_eq!(renew(&c, "k2", ab).err().unwrap().status, StatusCode::NOT_FOUND);
            assert_eq!(touch_of_c(&c, ab), old);
            let v = renew(&c, "k", ab).unwrap_or_else(|_| panic!());
            assert_eq!(v["batch_id"], json!(ab));
            let until = v["lease_until"].as_i64().unwrap();
            assert!((until - (now_s() + 120)).abs() <= 2, "{v}");
            // no lease: nothing to renew
            assert_eq!(renew(&c, "k", pb).unwrap_or_else(|_| panic!())["lease_until"], Value::Null);
        }
        // key-wide touch: every open leased batch of that key, no other key's
        set_touch(&app, ab, old);
        assert_eq!(touch_key(&app.db.lock().unwrap(), "k").unwrap(), 2);
        assert!(touch_of(&app, ab).unwrap() > old);
        assert!(touch_of(&app, bb).unwrap() > old);
        assert_eq!(touch_of(&app, ob), Some(old));
        // touching one batch
        set_touch(&app, ab, old);
        touch_batch(&app.db.lock().unwrap(), ab).unwrap();
        assert!(touch_of(&app, ab).unwrap() > old);
        // the HTTP route exists and is signed like the others (no key: 401, never 404/405)
        let router = Router::new().route("/v1/batches/{id}/renew", post(post_renew)).with_state(app.clone());
        let resp = tower_call(router, &format!("/v1/batches/{ab}/renew")).await;
        assert_eq!(resp, StatusCode::UNAUTHORIZED);
    }

    async fn tower_call(router: Router, path: &str) -> StatusCode {
        use tower::ServiceExt;
        let req = axum::http::Request::post(path).body(axum::body::Body::empty()).unwrap();
        router.oneshot(req).await.unwrap().status()
    }

    fn claimed(app: &Shared) -> Claimed {
        claim(app).unwrap().unwrap()
    }

    #[test]
    fn result_recording_is_atomic() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let (r, _) = create_batch(&app, "k", batch(files(1, "z"))).unwrap_or_else(|_| panic!());
        let bid = r["batch_id"].as_str().unwrap();
        let job = claimed(&app);
        assert_eq!(job.attempt, 1);
        // the event insert fails: nothing of the result may stay
        app.db
            .lock()
            .unwrap()
            .execute_batch("CREATE TEMP TRIGGER boom BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'boom'); END;")
            .unwrap();
        let res = record_result(&app, &mut app.db.lock().unwrap(), &job, json!({"verdict": "accepted"}));
        assert!(res.is_err());
        let c = app.db.lock().unwrap();
        let (st, result): (String, Option<String>) =
            c.query_row("SELECT state, result FROM jobs WHERE id=?1", [&job.jid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), result), ("running", None));
        let bst: String = c.query_row("SELECT state FROM batches WHERE id=?1", [bid], |r| r.get(0)).unwrap();
        assert_eq!(bst, "open");
        c.execute_batch("DROP TRIGGER boom").unwrap();
        drop(c);
        record_result(&app, &mut app.db.lock().unwrap(), &job, json!({"verdict": "accepted"})).unwrap();
        let (st, v) = result_of(&app, &job.jid);
        assert_eq!(st, "done");
        assert_eq!(v["attempt"], json!(1));
        let c = app.db.lock().unwrap();
        let kinds: Vec<String> = key_events(&c, "k", 0).unwrap().iter().map(|e| e["type"].as_str().unwrap().into()).collect();
        assert_eq!(kinds, ["job.done", "batch.done"]);
    }

    #[test]
    fn startup_closes_finished_open_batches() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let (r, _) = create_batch(&app, "k", batch(files(2, "w"))).unwrap_or_else(|_| panic!());
        let (r2, _) = create_batch(&app, "k", batch(files(1, "v"))).unwrap_or_else(|_| panic!());
        let bid = r["batch_id"].as_str().unwrap();
        // as an old crash left it: every job finished, the batch still open, no batch.done
        app.db.lock().unwrap().execute("UPDATE jobs SET state='done', result='{\"verdict\":\"accepted\"}' WHERE batch_id=?1", [bid]).unwrap();
        drop(app);
        let app = app_with(&dir, 1, 3600, 1800);
        let c = app.db.lock().unwrap();
        let st = |b: &str| c.query_row("SELECT state FROM batches WHERE id=?1", [b], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(st(bid), "done");
        assert_eq!(st(r2["batch_id"].as_str().unwrap()), "open");
        let ev = key_events(&c, "k", 0).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0]["type"], json!("batch.done"));
        assert_eq!(ev[0]["data"]["states"], json!({"done": 2}));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attempts_survive_restart_and_orphans_are_killed() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let (r, _) = create_batch(&app, "k", batch(files(1, "r"))).unwrap_or_else(|_| panic!());
        let jid = r["jobs"][0]["job_id"].as_str().unwrap().to_owned();
        let job = claimed(&app);
        assert_eq!((job.jid.as_str(), job.attempt), (jid.as_str(), 1));
        let cfg = clone_cfg(&app.cfg);
        drop(app);
        // restart: the kill command is called for the orphan first, then it is queued again with its count kept
        let killed = dir.join("killed.log");
        let kill = script(&dir, "kill.sh", &format!("echo \"$1\" >> {}\n", killed.display()));
        let slow_kill = script(&dir, "slowkill.sh", "sleep 30\n");
        let t0 = Instant::now();
        let k = vec![kill.to_string_lossy().into_owned()];
        let db = open_db_with(&dir.join("lts.db"), Some(&k)).unwrap();
        assert_eq!(std::fs::read_to_string(&killed).unwrap().trim(), jid);
        let (st, attempts): (String, i64) =
            db.query_row("SELECT state, attempts FROM jobs WHERE id=?1", [&jid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), attempts), ("queued", 1));
        // a kill command that hangs is given up on (bounded); tested with a short limit
        let t1 = Instant::now();
        run_kill_blocking(&[slow_kill.to_string_lossy().into_owned()], &jid, Duration::from_millis(300));
        assert!(t1.elapsed() < Duration::from_secs(5));
        assert!(t0.elapsed() < Duration::from_secs(10));
        let app = new_app(cfg, HashMap::new(), db);
        assert_eq!(job_attempts(&app, &jid), 1);
        start_workers(&app);
        wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        let (st, v) = result_of(&app, &jid);
        assert_eq!(st, "done");
        assert_eq!(v["attempt"], json!(2));
        assert_eq!(job_attempts(&app, &jid), 2);
        let c = app.db.lock().unwrap();
        let j = c.query_row("SELECT * FROM jobs WHERE id=?1", [&jid], job_json).unwrap();
        assert_eq!(j["attempts"], json!(2));
        let ev = key_events(&c, "k", 0).unwrap();
        assert_eq!(ev[0]["data"]["result"]["attempt"], json!(2));
    }

    /// Retention: every way a job becomes final erases its content (sha256 and size stay) and truncates the WAL.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retention_on_every_final_path() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let content = |jid: &str| -> (String, i64, Option<String>, Option<i64>) {
            app.db.lock().unwrap().query_row(
                "SELECT state, length(content), content_sha256, content_bytes FROM jobs WHERE id=?1", [jid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
        };
        let want_sha = sha256_hex(b"theorem x : True := trivial");
        let wal = dir.join("lts.db-wal");
        let mk = |p: &str, cbid: Option<&str>| {
            let mut b = batch(files(2, p));
            b.client_batch_id = cbid.map(Into::into);
            b.lease_s = Some(60);
            b
        };
        let (run, _) = create_batch(&app, "k", mk("run", Some("site:run"))).unwrap_or_else(|_| panic!());
        let (one, _) = create_batch(&app, "k", mk("one", None)).unwrap_or_else(|_| panic!());
        let (all, _) = create_batch(&app, "k", mk("all", Some("site:all"))).unwrap_or_else(|_| panic!());
        let (lease, _) = create_batch(&app, "k", mk("lease", None)).unwrap_or_else(|_| panic!());
        let jids = |r: &Value| -> Vec<String> {
            r["jobs"].as_array().unwrap().iter().map(|j| j["job_id"].as_str().unwrap().to_owned()).collect()
        };
        // queued: content kept, with its sha256 and size
        assert_eq!(content(&jids(&one)[0]), ("queued".into(), 27, Some(want_sha.clone()), Some(27)));
        // DELETE /v1/jobs/{id}
        {
            let mut c = app.db.lock().unwrap();
            let tx = c.transaction().unwrap();
            cancel_one(&app, &tx, "k", &jids(&one)[0]).unwrap_or_else(|_| panic!());
            tx.commit().unwrap();
            truncate_wal(&c);
        }
        assert_eq!(content(&jids(&one)[0]), ("cancelled".into(), 0, Some(want_sha.clone()), Some(27)));
        assert_eq!(content(&jids(&one)[1]).1, 27);
        assert_eq!(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
        // DELETE /v1/batches/{id}
        {
            let mut c = app.db.lock().unwrap();
            let tx = c.transaction().unwrap();
            let bid = all["batch_id"].as_str().unwrap();
            assert_eq!(cancel_jobs(&app, &tx, bid, None).unwrap(), 2);
            maybe_finish_batch(&tx, bid).unwrap();
            tx.commit().unwrap();
        }
        for j in jids(&all) {
            assert_eq!(content(&j).1, 0);
        }
        // a repeated client_batch_id after the content is gone: the same answer, no content needed
        let (again, dup) = create_batch(&app, "k", mk("all", Some("site:all"))).unwrap_or_else(|_| panic!());
        assert!(dup);
        assert_eq!(again["jobs"], all["jobs"]);
        // lease expiry
        set_touch(&app, lease["batch_id"].as_str().unwrap(), now_s() - 61);
        assert_eq!(expire_leases(&app).unwrap(), 2);
        for j in jids(&lease) {
            assert_eq!(content(&j).0, "cancelled");
            assert_eq!(content(&j).1, 0);
        }
        assert_eq!(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
        // startup requeue of a running job: content kept (not final yet)
        let job = claimed(&app);
        assert_eq!(job.jid, jids(&run)[0]);
        drop(job);
        let cfg = clone_cfg(&app.cfg);
        drop(app);
        let app = new_app(cfg, HashMap::new(), open_db(&dir.join("lts.db")).unwrap());
        let content = |jid: &str| -> (String, i64) {
            app.db.lock().unwrap().query_row("SELECT state, length(content) FROM jobs WHERE id=?1", [jid],
                |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        assert_eq!(content(&jids(&run)[0]), ("queued".into(), 27));
        // a result (worker -> record_result): content erased, the result names its sha256, WAL truncated
        start_workers(&app);
        wait_done(&app, run["batch_id"].as_str().unwrap()).await;
        wait_done(&app, one["batch_id"].as_str().unwrap()).await;
        for j in jids(&run).iter().chain(&jids(&one)[1..]) {
            assert_eq!(content(j).1, 0);
            let (st, v) = result_of(&app, j);
            assert_eq!(st, "done");
            assert_eq!(v["content_sha256"], json!(want_sha));
        }
        assert_eq!(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
        let (again, dup) = create_batch(&app, "k", mk("run", Some("site:run"))).unwrap_or_else(|_| panic!());
        assert!(dup);
        assert_eq!(again["jobs"], run["jobs"]);
    }

    fn job_attempts(app: &Shared, jid: &str) -> i64 {
        app.db.lock().unwrap().query_row("SELECT attempts FROM jobs WHERE id=?1", [jid], |r| r.get(0)).unwrap()
    }

    #[test]
    fn file_size_limit_2mib() {
        let dir = tmpdir();
        let app = app_with(&dir, 1, 3600, 1800);
        let mk = |n: usize| batch(vec![FileIn { id: None, path: "big.lean".into(), content: "a".repeat(n), order: None }]);
        assert!(create_batch(&app, "k", mk(1_900_000)).is_ok());
        assert!(create_batch(&app, "k", mk(2 << 20)).is_ok());
        let e = create_batch(&app, "k", mk((2 << 20) + 1)).err().unwrap();
        assert_eq!(e.status, StatusCode::BAD_REQUEST);
        // several full-size files, JSON-encoded, still fit one request body
        const { assert!(MAX_BODY_BYTES >= 8 * MAX_FILE_BYTES + (1 << 20)) };
    }

    #[tokio::test]
    async fn read_capped_keeps_first_bytes_and_drains() {
        use tokio::io::AsyncReadExt;
        let src = tokio::io::repeat(b'x').take(10 << 20);
        let got = read_capped(src, 4 << 20).await;
        assert_eq!(got.len(), 4 << 20);
        let got = read_capped(&b"short"[..], 4 << 20).await;
        assert_eq!(got, b"short");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checker_output_is_bounded() {
        let dir = tmpdir();
        let base = app_with(&dir, 1, 3600, 1800);
        // 12 MiB on stderr, 6 MiB on stdout, then a verdict line that is past the cap
        let noisy = script(
            &dir,
            "noisy.sh",
            "cat >/dev/null\nhead -c 12582912 /dev/zero | tr '\\0' e >&2\nhead -c 6291456 /dev/zero | tr '\\0' o\n\
             echo\necho '{\"verdict\":\"accepted\"}'\n",
        );
        let app = with_cfg(&base, &dir, |c| c.check = vec![noisy.to_string_lossy().into_owned()]);
        let (r, _) = create_batch(&app, "k", batch(files(1, "loud"))).unwrap_or_else(|_| panic!());
        start_workers(&app);
        wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        let (st, v) = result_of(&app, r["jobs"][0]["job_id"].as_str().unwrap());
        // the checker ran to its end (pipes drained), and its verdict, past the kept 4 MiB, was not seen
        assert_eq!(st, "failed");
        assert!(v["reason"].as_str().unwrap().contains("no verdict"), "{v}");
        assert_eq!(v["log"].as_str().unwrap().len(), 2000);
        assert_eq!(v["attempt"], json!(1));
    }

    /// A checker killed by a signal (its exit trap never ran) gets the kill command (cleanup) before its result is
    /// final; a checker that answers normally does not (review r6, 8).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sigkilled_checker_is_cleaned_up_before_final() {
        let dir = tmpdir();
        let base = app_with(&dir, 1, 3600, 1800);
        let killed = dir.join("cleanup.log");
        // the kill command notes the job id and the job's state in the database at that moment
        let db = dir.join("lts.db");
        let kill = script(&dir, "cleanup.sh", &format!(
            "echo \"$1 $(sqlite3 {db} \"SELECT state FROM jobs WHERE id='$1'\" 2>/dev/null || echo nosqlite)\" >> {}\n",
            killed.display(), db = db.display()));
        let dying = script(&dir, "dying.sh", "cat >/dev/null\ncase \"$1\" in *die*) kill -9 $$;; esac\necho '{\"verdict\":\"accepted\"}'\n");
        let app = with_cfg(&base, &dir, |c| {
            c.check = vec![dying.to_string_lossy().into_owned()];
            c.kill = Some(vec![kill.to_string_lossy().into_owned()]);
        });
        let (r, _) = create_batch(&app, "k", batch(vec![file("die.lean", None), file("ok.lean", None)])).unwrap_or_else(|_| panic!());
        start_workers(&app);
        wait_done(&app, r["batch_id"].as_str().unwrap()).await;
        let die = r["jobs"][0]["job_id"].as_str().unwrap();
        let (st, v) = result_of(&app, die);
        assert_eq!(st, "failed");
        assert!(v["reason"].as_str().unwrap().contains("no verdict"), "{v}");
        let (st, _) = result_of(&app, r["jobs"][1]["job_id"].as_str().unwrap());
        assert_eq!(st, "done");
        let log = std::fs::read_to_string(&killed).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        // once per try of the dying job (it may be retried), never for the one that answered
        assert!(!lines.is_empty() && lines.iter().all(|l| l.starts_with(die)), "{log}");
        // not final yet when the cleanup ran
        assert!(lines.iter().all(|l| !l.ends_with(" failed") && !l.ends_with(" done")), "{log}");
    }
}
