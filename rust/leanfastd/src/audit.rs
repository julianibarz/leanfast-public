//! `leanfastd audit`: re-runs the rejections the server marked with stock Lean and records
//! disagreements.
//!
//! Records wait in `STORE/audit/pending/`. Each is checked once; the outcome goes to
//! `STORE/audit/results.jsonl`, and a record whose stock result differs is kept in
//! `STORE/audit/disagreed/` and described in `STORE/audit/disagreements.jsonl`. Checks run one at a
//! time. This command writes only below `STORE/audit/`; the result cache stays the server's.

use crate::proc;
use lf_core::config::Config;
use lf_core::engine::split_module_name;
use lf_core::json::Json;
use lf_core::platform;
use lf_core::verdict::AuditRecord;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Default, Debug, PartialEq)]
pub struct AuditSummary {
    pub audited: usize,
    pub agreed: usize,
    pub disagreed: usize,
    /// Stock could not be run in a comparable way (timeout, signal, stderr output, odd file name).
    pub inconclusive: usize,
}

struct StockRun {
    stdout: Vec<u8>,
    exit_code: i32,
    method: &'static str,
}

fn replace_all(hay: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return hay.to_vec();
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

fn stock(cfg: &Config, arg: &str, cwd: &Path, env: &[(String, String)]) -> Result<(Vec<u8>, i32), String> {
    let mut cmd = Command::new(&cfg.stock_lean);
    cmd.arg(arg).current_dir(cwd);
    proc::apply_client_env(&mut cmd, env);
    let deadline = Instant::now() + Duration::from_secs_f64(cfg.timeout_s.min(1e9));
    let done = proc::run(&mut cmd, None, Some(deadline)).map_err(|e| format!("cannot run stock lean: {e}"))?;
    if done.killed {
        return Err("stock lean exceeded the timeout".into());
    }
    if !done.stderr.is_empty() {
        return Err("stock lean wrote to stderr".into());
    }
    match done.status.code() {
        Some(c) => Ok((done.stdout, c)),
        None => Err("stock lean was killed by a signal".into()),
    }
}

/// Repeats the check as the client's `lean FILE` would have run it.
///
/// If the file on disk still holds the audited bytes it is checked where it is. Otherwise the bytes are
/// written to a scratch tree laid out so that stock derives the same main module name (the file's path
/// relative to the working directory decides it), and the scratch path is replaced by the original name
/// in the output.
fn rerun(cfg: &Config, rec: &AuditRecord, scratch: &Path) -> Result<StockRun, String> {
    let cwd = Path::new(&rec.cwd);
    let original = cwd.join(&rec.file_name);
    let unchanged = |p: &Path| fs::read(p).map(|b| b == rec.contents).unwrap_or(false);
    if unchanged(&original) {
        let (stdout, exit_code) = stock(cfg, &rec.file_name, cwd, &rec.env)?;
        if unchanged(&original) {
            return Ok(StockRun { stdout, exit_code, method: "in place" });
        }
    }

    let _ = fs::remove_dir_all(scratch);
    let root = scratch.join("root");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let root = fs::canonicalize(&root).map_err(|e| e.to_string())?;
    let base = Path::new(&rec.file_name).file_name().and_then(|b| b.to_str()).ok_or("the file name has no last component")?;
    let (run_cwd, copy): (PathBuf, PathBuf) = match &rec.main_module {
        // Outside the working directory stock uses `_stdin`; keep the copy outside as well.
        None => {
            let empty = root.join("cwd");
            fs::create_dir_all(&empty).map_err(|e| e.to_string())?;
            (empty, root.join("file").join(base))
        }
        Some(module) => {
            let comps = split_module_name(module);
            let stem = match base.rfind('.') {
                Some(0) | None => base,
                Some(i) => &base[..i],
            };
            if comps.last().map(String::as_str) != Some(stem) {
                return Err("the file name does not match its module name (symbolic link?)".into());
            }
            let mut p = root.clone();
            for c in &comps[..comps.len() - 1] {
                p.push(c);
            }
            (root.clone(), p.join(base))
        }
    };
    fs::create_dir_all(copy.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(&copy, &rec.contents).map_err(|e| e.to_string())?;
    let arg = copy.to_str().ok_or("scratch path is not UTF-8")?.to_string();
    // Relative search path entries meant the client's working directory.
    let env: Vec<(String, String)> = rec
        .env
        .iter()
        .map(|(k, v)| {
            if k == "LEAN_PATH" {
                let abs: Vec<String> = v
                    .split(':')
                    .map(|e| if e.is_empty() || e.starts_with('/') { e.to_string() } else { cwd.join(e).to_string_lossy().into_owned() })
                    .collect();
                (k.clone(), abs.join(":"))
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect();
    let (stdout, exit_code) = stock(cfg, &arg, &run_cwd, &env)?;
    let stdout = replace_all(&stdout, arg.as_bytes(), rec.file_name.as_bytes());
    let _ = fs::remove_dir_all(scratch);
    Ok(StockRun { stdout, exit_code, method: "copy" })
}

fn append_line(path: &Path, j: &Json) -> io::Result<()> {
    let mut f = fs::File::options().create(true).append(true).open(path)?;
    f.write_all(format!("{j}\n").as_bytes())
}

/// Audits up to `limit` pending records, oldest first.
pub fn run_audit(cfg: &Config, limit: Option<usize>, progress: &mut dyn Write) -> io::Result<AuditSummary> {
    let audit = cfg.store.join("audit");
    let pending = audit.join("pending");
    let done = audit.join("done");
    let disagreed = audit.join("disagreed");
    for d in [&pending, &done, &disagreed] {
        fs::create_dir_all(d)?;
    }
    let scratch = audit.join(format!("scratch-{}", std::process::id()));
    let mut files: Vec<(u64, PathBuf)> = fs::read_dir(&pending)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "rec"))
        .filter_map(|e| Some((platform::mtime_ms(&e.metadata().ok()?), e.path())))
        .collect();
    files.sort();
    let mut sum = AuditSummary::default();
    for (_, path) in files.into_iter().take(limit.unwrap_or(usize::MAX)) {
        let name = path.file_name().unwrap().to_owned();
        let rec = match fs::read(&path).map_err(|e| e.to_string()).and_then(|b| AuditRecord::decode(&b).map_err(|e| e.to_string())) {
            Ok(r) => r,
            Err(e) => {
                writeln!(progress, "skipping {}: {e}", path.display())?;
                let _ = fs::rename(&path, done.join(&name));
                continue;
            }
        };
        sum.audited += 1;
        let t0 = Instant::now();
        let outcome = rerun(cfg, &rec, &scratch);
        let mut line = Json::obj()
            .with("t", platform::rfc3339(platform::now_ms()))
            .with("key", rec.key_hex.as_str())
            .with("file", rec.file_name.as_str())
            .with("answered_by", rec.path.as_str())
            .with("code", rec.exit_code)
            .with("stock_s", (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0);
        match outcome {
            Err(reason) => {
                sum.inconclusive += 1;
                line = line.with("result", "inconclusive").with("reason", reason.as_str());
                writeln!(progress, "inconclusive  {}  ({reason})", rec.file_name)?;
                fs::rename(&path, done.join(&name))?;
            }
            Ok(run) => {
                let same = run.exit_code == rec.exit_code && run.stdout == rec.stdout;
                line = line.with("method", run.method).with("stock_code", run.exit_code);
                if same {
                    sum.agreed += 1;
                    line = line.with("result", "agree");
                    writeln!(progress, "agree         {}", rec.file_name)?;
                    fs::rename(&path, done.join(&name))?;
                } else {
                    sum.disagreed += 1;
                    line = line.with("result", "disagree");
                    writeln!(progress, "DISAGREE      {}  (ours {}, stock {})", rec.file_name, rec.exit_code, run.exit_code)?;
                    let detail = line
                        .clone()
                        .with("record", disagreed.join(&name).to_string_lossy().as_ref())
                        .with("ours", String::from_utf8_lossy(&rec.stdout).as_ref())
                        .with("stock", String::from_utf8_lossy(&run.stdout).as_ref());
                    append_line(&audit.join("disagreements.jsonl"), &detail)?;
                    fs::rename(&path, disagreed.join(&name))?;
                }
            }
        }
        append_line(&audit.join("results.jsonl"), &line)?;
    }
    let _ = fs::remove_dir_all(&scratch);
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_every_occurrence() {
        assert_eq!(replace_all(b"/t/a.lean:1:0: x /t/a.lean", b"/t/a.lean", b"a.lean"), b"a.lean:1:0: x a.lean");
        assert_eq!(replace_all(b"abc", b"", b"x"), b"abc");
        assert_eq!(replace_all(b"aaa", b"aa", b"b"), b"ba");
    }
}
