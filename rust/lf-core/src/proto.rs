//! Wire protocol, shared by the socket and the spool transport.
//!
//! A frame is `magic (4 bytes) | payload length (u32 LE) | payload`. A client sends one request frame.
//! The server answers with zero or more heartbeat frames followed by exactly one final frame; a
//! verdict's output larger than `CHUNK` comes, for a client that asked (`CHUNKS_ENV`), as
//! `Response::Chunk` frames just before it.
//! Spool files hold one frame each (no heartbeats), but for the parts of a verdict: its `Chunk` frames
//! and then its `Verdict` frame, one after the other in the one reply file.

use std::io::{self, Read, Write};

pub const REQUEST_MAGIC: [u8; 4] = *b"LFq1";
pub const RESPONSE_MAGIC: [u8; 4] = *b"LFr1";
/// Upper bound on a payload; larger frames are a protocol error.
pub const MAX_FRAME: usize = 1 << 30;
/// The most output one `Response::Chunk` carries: a larger verdict reaches a client that asked
/// (`CHUNKS_ENV`) as a sequence of frames of this size, so that neither side holds a frame of the
/// whole output, and none exceeds `MAX_FRAME`.
pub const CHUNK: usize = 64 << 20;

#[derive(Debug)]
pub struct ProtoError(pub &'static str);

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "protocol error: {}", self.0)
    }
}

impl From<ProtoError> for io::Error {
    fn from(e: ProtoError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e.0)
    }
}

/// Field encoder: fixed-width little-endian integers and length-prefixed byte strings.
#[derive(Default)]
pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
    }
    pub fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
    pub fn opt_str(&mut self, v: Option<&str>) {
        match v {
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
            None => self.u8(0),
        }
    }
    pub fn pairs(&mut self, v: &[(String, String)]) {
        self.u32(v.len() as u32);
        for (k, val) in v {
            self.str(k);
            self.str(val);
        }
    }
    pub fn strs(&mut self, v: &[String]) {
        self.u32(v.len() as u32);
        for s in v {
            self.str(s);
        }
    }
}

pub struct Dec<'a> {
    b: &'a [u8],
}

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Dec { b }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.b.len() < n {
            return Err(ProtoError("truncated"));
        }
        let (head, tail) = self.b.split_at(n);
        self.b = tail;
        Ok(head)
    }
    pub fn u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Result<u32, ProtoError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64, ProtoError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32, ProtoError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn bytes(&mut self) -> Result<&'a [u8], ProtoError> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn str(&mut self) -> Result<String, ProtoError> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| ProtoError("invalid UTF-8"))
    }
    pub fn opt_str(&mut self) -> Result<Option<String>, ProtoError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.str()?)),
            _ => Err(ProtoError("bad option tag")),
        }
    }
    pub fn pairs(&mut self) -> Result<Vec<(String, String)>, ProtoError> {
        let n = self.u32()? as usize;
        let mut v = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            v.push((self.str()?, self.str()?));
        }
        Ok(v)
    }
    pub fn strs(&mut self) -> Result<Vec<String>, ProtoError> {
        let n = self.u32()? as usize;
        let mut v = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            v.push(self.str()?);
        }
        Ok(v)
    }
    pub fn finish(&self) -> Result<(), ProtoError> {
        if self.b.is_empty() {
            Ok(())
        } else {
            Err(ProtoError("trailing bytes"))
        }
    }
}

/// What the client sends for `leanfast FILE`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CheckMsg {
    /// The arguments after the program name, exactly as given (for now always one file name).
    pub argv: Vec<String>,
    /// Absolute working directory.
    pub cwd: String,
    /// The `LEAN*` environment (without `LEANFAST_*`), sorted by name.
    pub env: Vec<(String, String)>,
    /// See `CheckRequest::main_module`.
    pub main_module: Option<String>,
    pub contents: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Check(CheckMsg),
    Status,
    Cancel(u64),
    Shed,
    Shutdown,
    Ping,
    /// `Status`, after which the server starts a new counting period (`since_reset` in the answer).
    StatusReset,
    /// Empties the quarantine: every file is checked by the engine again.
    QuarantineClear,
    /// Writes the profiler's samples to this directory (absolute) and starts a new window.
    Profile(String),
    /// Writes the stack of every thread of the server to this directory (absolute).
    Stacks(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    /// The answer stock Lean would have given.
    Verdict { exit_code: i32, stdout: Vec<u8> },
    /// Answer to a control request (`status` JSON, acknowledgements).
    Text(String),
    Error(String),
    /// "Still working": sent while a check runs so the client can tell a busy server from a dead one.
    Heartbeat,
    /// A heartbeat that says the request's check is running, not queued: an end of the server from
    /// now on is one the request may have caused. Sent only to a client that asked for it
    /// (`BEATS_ENV`); a client that did not would not know it.
    Running,
    /// No verdict, on purpose: the check was stopped (timeout, cancel, memory limit, machine capacity,
    /// quarantine) or could not be checked (`exit_code` 70, an internal error). The client prints
    /// `reason` on stderr and exits with `exit_code`.
    Killed { exit_code: i32, reason: String },
    /// The server leaves for a fresh process and did not answer this request. The client waits for a
    /// server to come back and sends the request again. `instance` names the server that is leaving,
    /// so that the client can tell it from its successor.
    Retry { instance: u64, reason: String },
    /// `Retry`, with the run time of the request's check in this server and the ones before it
    /// (`RAN_ENV`): the client sends it with the request again, and the next server's deadline counts
    /// it. Sent only to a client that sent `RAN_ENV`.
    RetryRan { instance: u64, reason: String, ran_ms: u64 },
    /// The next part of a verdict's output: the parts, in order, then the `Verdict` frame with the rest
    /// of it, make the whole output. Sent only to a client that asked (`CHUNKS_ENV`), and only once the
    /// server has the whole verdict: the `Verdict` frame always follows.
    Chunk(Vec<u8>),
}

/// Set by a client in a check request's environment when it hands over a file that crashed or stalled
/// another server: the server runs it as a crash suspect, alone and isolated, and leaves the variable out
/// of the request's identity. A server that does not know it passes it on as any `LEAN*` variable.
pub const SUSPECT_ENV: &str = "LEANFAST_SUSPECT";

/// Set by a client in a check request's environment when it reads `Response::Running` (and, over the
/// spool, the marker `rep/NAME.run`): the server then says when the check runs. Like `SUSPECT_ENV`,
/// out of the request's identity.
pub const BEATS_ENV: &str = "LEANFAST_BEATS";

/// Set by a client in a check request's environment: the run time in milliseconds of the request's
/// check in servers that left before answering it (0 at first). The server's deadline (`timeout_s`)
/// counts it, and it answers such a client `Response::RetryRan`. Out of the request's identity.
pub const RAN_ENV: &str = "LEANFAST_RAN_MS";

/// Set by a client in a check request's environment when it reads `Response::Chunk`: the server then
/// sends an output larger than `CHUNK` in parts, and an output of any size gets through (one that does
/// not fit `MAX_FRAME` is an internal error for a client that did not ask). Like `BEATS_ENV`, out of
/// the request's identity.
pub const CHUNKS_ENV: &str = "LEANFAST_CHUNKS";

/// The argument (before the file, among the `-D` options) of a module compile: `lean FILE -o … -i … -c …
/// --setup … --json`, what `lake build` runs. Its value is the compile's description, JSON (the engine's
/// `CompileSpec.parse`); the verdict's output is then the envelope of `compile` (the output and the files
/// written), never kept in the result cache.
pub const COMPILE_ARG: &str = "-Dleanfast.compile=";

/// A module compile's answer: `MAGIC`, then sections of a u16 name length, the name, a u64 length and the
/// bytes, all little-endian (the engine's `compileEnvelope`). "stdout" is the output; every other name is
/// the suffix of a file written (".olean", ".olean.server", ".olean.private", ".ir", ".ir.sig", ".ilean",
/// ".c"). An answer without `MAGIC` is the output alone (an error before the module was elaborated).
pub mod compile {
    pub const MAGIC: &[u8] = b"LFMOD1\n";

    /// The sections of an envelope; `None` if `bytes` is not one, or is cut.
    pub fn decode(bytes: &[u8]) -> Option<Vec<(String, &[u8])>> {
        let mut rest = bytes.strip_prefix(MAGIC)?;
        let mut out = Vec::new();
        while !rest.is_empty() {
            let (n, r) = rest.split_first_chunk::<2>()?;
            let n = u16::from_le_bytes(*n) as usize;
            let name = std::str::from_utf8(r.get(..n)?).ok()?.to_string();
            let (l, r) = r[n..].split_first_chunk::<8>()?;
            let l = usize::try_from(u64::from_le_bytes(*l)).ok()?;
            out.push((name, r.get(..l)?));
            rest = &r[l..];
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn decodes_and_rejects_cut() {
            let mut b = super::MAGIC.to_vec();
            for (n, d) in [("stdout", &b"hi\n"[..]), (".olean", &[0u8, 1, 2][..])] {
                b.extend((n.len() as u16).to_le_bytes());
                b.extend(n.as_bytes());
                b.extend((d.len() as u64).to_le_bytes());
                b.extend(d);
            }
            let s = super::decode(&b).unwrap();
            assert_eq!(s, vec![("stdout".to_string(), &b"hi\n"[..]), (".olean".to_string(), &[0u8, 1, 2][..])]);
            assert!(super::decode(&b[..b.len() - 1]).is_none());
            assert!(super::decode(b"plain output").is_none());
        }
    }
}

/// The start of the reason of an answer for a file that crashed a server (`killed`, SIGABRT).
pub const CRASHED_REASON: &str = "killed: crashed the server";
/// The start of the reason of an answer for a check that stalled (70), and the words of the answer for a
/// file in the quarantine for a stall.
pub const STALLED_REASON: &str = "internal error: the check stalled";
pub const STALLED_QUARANTINE: &str = "stalled the server";

/// Whether an answer says that the file crashed or stalled the server: the answers a client hands over,
/// once, to another server as a suspect.
pub fn crashed_or_stalled(exit_code: i32, reason: &str) -> bool {
    (exit_code == -libc::SIGABRT && reason.starts_with(CRASHED_REASON))
        || (exit_code == 70 && (reason.starts_with(STALLED_REASON) || reason.lines().next().unwrap_or("").contains(STALLED_QUARANTINE)))
}

fn frame(magic: [u8; 4], body: Enc) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.0.len() + 8);
    out.extend_from_slice(&magic);
    out.extend_from_slice(&(body.0.len() as u32).to_le_bytes());
    out.extend_from_slice(&body.0);
    out
}

impl Request {
    /// The complete frame, ready to be written in one call.
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        match self {
            Request::Check(m) => {
                e.0.reserve(m.contents.len() + 256);
                e.u8(1);
                e.strs(&m.argv);
                e.str(&m.cwd);
                e.pairs(&m.env);
                e.opt_str(m.main_module.as_deref());
                e.bytes(&m.contents);
            }
            Request::Status => e.u8(2),
            Request::Cancel(id) => {
                e.u8(3);
                e.u64(*id);
            }
            Request::Shed => e.u8(4),
            Request::Shutdown => e.u8(5),
            Request::Ping => e.u8(6),
            Request::StatusReset => e.u8(7),
            Request::QuarantineClear => e.u8(8),
            Request::Profile(dir) => {
                e.u8(10);
                e.str(dir);
            }
            Request::Stacks(dir) => {
                e.u8(11);
                e.str(dir);
            }
        }
        frame(REQUEST_MAGIC, e)
    }

    pub fn decode(payload: &[u8]) -> Result<Request, ProtoError> {
        let mut d = Dec::new(payload);
        let r = match d.u8()? {
            1 => Request::Check(CheckMsg {
                argv: d.strs()?,
                cwd: d.str()?,
                env: d.pairs()?,
                main_module: d.opt_str()?,
                contents: d.bytes()?.to_vec(),
            }),
            2 => Request::Status,
            3 => Request::Cancel(d.u64()?),
            4 => Request::Shed,
            5 => Request::Shutdown,
            6 => Request::Ping,
            7 => Request::StatusReset,
            8 => Request::QuarantineClear,
            10 => Request::Profile(d.str()?),
            11 => Request::Stacks(d.str()?),
            _ => return Err(ProtoError("unknown request kind")),
        };
        d.finish()?;
        Ok(r)
    }
}

impl Response {
    /// The frame of `Response::Verdict` without owning the output.
    pub fn encode_verdict(exit_code: i32, stdout: &[u8]) -> Vec<u8> {
        let mut e = Enc::default();
        e.0.reserve(stdout.len() + 16);
        e.u8(1);
        e.i32(exit_code);
        e.bytes(stdout);
        frame(RESPONSE_MAGIC, e)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        match self {
            Response::Verdict { exit_code, stdout } => return Response::encode_verdict(*exit_code, stdout),
            Response::Text(t) => {
                e.u8(3);
                e.str(t);
            }
            Response::Error(t) => {
                e.u8(4);
                e.str(t);
            }
            Response::Heartbeat => e.u8(5),
            Response::Running => e.u8(10),
            Response::Killed { exit_code, reason } => {
                e.u8(6);
                e.i32(*exit_code);
                e.str(reason);
            }
            Response::Retry { instance, reason } => {
                e.u8(7);
                e.u64(*instance);
                e.str(reason);
            }
            Response::RetryRan { instance, reason, ran_ms } => {
                e.u8(11);
                e.u64(*instance);
                e.str(reason);
                e.u64(*ran_ms);
            }
            Response::Chunk(part) => {
                e.u8(12);
                e.bytes(part);
            }
        }
        frame(RESPONSE_MAGIC, e)
    }

    pub fn decode(payload: &[u8]) -> Result<Response, ProtoError> {
        let mut d = Dec::new(payload);
        let r = match d.u8()? {
            1 => Response::Verdict { exit_code: d.i32()?, stdout: d.bytes()?.to_vec() },
            3 => Response::Text(d.str()?),
            4 => Response::Error(d.str()?),
            5 => Response::Heartbeat,
            10 => Response::Running,
            6 => Response::Killed { exit_code: d.i32()?, reason: d.str()? },
            7 => Response::Retry { instance: d.u64()?, reason: d.str()? },
            11 => Response::RetryRan { instance: d.u64()?, reason: d.str()?, ran_ms: d.u64()? },
            12 => Response::Chunk(d.bytes()?.to_vec()),
            _ => return Err(ProtoError("unknown response kind")),
        };
        d.finish()?;
        Ok(r)
    }
}

/// The size of the frame of a `Verdict` with `out_len` bytes of output.
pub fn verdict_frame_len(out_len: usize) -> usize {
    8 + 1 + 4 + 4 + out_len
}

/// Writes the answer of a verdict without building a frame of the output: for a client that reads
/// `Response::Chunk` (`chunked`), an output larger than `chunk` as parts of `chunk` bytes then the
/// `Verdict` with the rest; otherwise the one `Verdict` frame. The frames' heads are written apart from
/// the output, which is never copied.
pub fn write_verdict<W: Write>(w: &mut W, exit_code: i32, stdout: &[u8], chunked: bool, chunk: usize) -> io::Result<()> {
    let head = |kind: u8, extra: &[u8], len: usize| {
        let mut h = Vec::with_capacity(32);
        h.extend_from_slice(&RESPONSE_MAGIC);
        h.extend_from_slice(&((1 + extra.len() + 4 + len) as u32).to_le_bytes());
        h.push(kind);
        h.extend_from_slice(extra);
        h.extend_from_slice(&(len as u32).to_le_bytes());
        h
    };
    let mut rest = stdout;
    if chunked {
        let chunk = chunk.max(1);
        while rest.len() > chunk {
            let (part, more) = rest.split_at(chunk);
            w.write_all(&head(12, &[], part.len()))?;
            w.write_all(part)?;
            rest = more;
        }
    }
    if verdict_frame_len(rest.len()) - 8 > u32::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an output too large for one frame"));
    }
    w.write_all(&head(1, &exit_code.to_le_bytes(), rest.len()))?;
    w.write_all(rest)?;
    w.flush()
}

/// Reads one frame and returns its payload.
pub fn read_frame<R: Read>(r: &mut R, magic: [u8; 4]) -> io::Result<Vec<u8>> {
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    if head[..4] != magic {
        return Err(ProtoError("bad magic").into());
    }
    let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(ProtoError("frame too large").into());
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(payload)
}

/// Splits a complete in-memory frame (a spool file) into its payload.
pub fn unframe(bytes: &[u8], magic: [u8; 4]) -> Result<&[u8], ProtoError> {
    if bytes.len() < 8 || bytes[..4] != magic {
        return Err(ProtoError("bad magic"));
    }
    let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if bytes.len() - 8 != len {
        return Err(ProtoError("length mismatch"));
    }
    Ok(&bytes[8..])
}

pub fn write_response<W: Write>(w: &mut W, resp: &Response) -> io::Result<()> {
    w.write_all(&resp.encode())?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        let check = Request::Check(CheckMsg {
            argv: vec!["a b.lean".into()],
            cwd: "/w".into(),
            env: vec![("LEAN_PATH".into(), "/x:/y".into())],
            main_module: Some("«.oma».x".into()),
            contents: vec![0, 255, 10],
        });
        for r in [check, Request::Status, Request::Cancel(77), Request::Shed, Request::Shutdown, Request::Ping, Request::StatusReset, Request::QuarantineClear, Request::Profile("/tmp/p".into()), Request::Stacks("/tmp/s".into())] {
            let f = r.encode();
            let mut cur = io::Cursor::new(&f);
            let p = read_frame(&mut cur, REQUEST_MAGIC).unwrap();
            assert_eq!(Request::decode(&p).unwrap(), r);
            assert_eq!(unframe(&f, REQUEST_MAGIC).unwrap(), &p[..]);
        }
    }

    #[test]
    fn responses_round_trip_and_reject_damage() {
        for r in [
            Response::Verdict { exit_code: 1, stdout: b"x: error\n".to_vec() },
            Response::Text("{}".into()),
            Response::Error("e".into()),
            Response::Heartbeat,
            Response::Running,
            Response::Killed { exit_code: 137, reason: "killed: memory limit".into() },
            Response::Retry { instance: u64::MAX - 5, reason: "the server is restarting".into() },
            Response::RetryRan { instance: 7, reason: "the server is restarting".into(), ran_ms: 98_908 },
            Response::Chunk(b"part".to_vec()),
        ] {
            let f = r.encode();
            assert_eq!(Response::decode(unframe(&f, RESPONSE_MAGIC).unwrap()).unwrap(), r);
            assert!(unframe(&f[..f.len() - 1], RESPONSE_MAGIC).is_err() || f.len() == 9);
            assert!(unframe(&f, REQUEST_MAGIC).is_err());
        }
        assert!(Response::decode(&[1, 0]).is_err());
        // Kinds 2, 8 and 9 are retired: no server sends them and no client reads them.
        for gone in [2, 8, 9] {
            assert!(Response::decode(&[gone, 0, 0, 0, 0]).is_err());
        }
    }

    #[test]
    fn verdicts_are_written_whole_or_in_parts() {
        let out: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        // A client that does not read parts: one frame, the same as `encode_verdict`'s.
        let mut w = Vec::new();
        write_verdict(&mut w, 1, &out, false, 7).unwrap();
        assert_eq!(w, Response::encode_verdict(1, &out));
        assert_eq!(w.len(), verdict_frame_len(out.len()));
        for (chunk, parts) in [(7, 142), (100, 9), (999, 1), (1000, 0), (5000, 0)] {
            let mut w = Vec::new();
            write_verdict(&mut w, 1, &out, true, chunk).unwrap();
            let mut cur = io::Cursor::new(&w);
            let mut got = Vec::new();
            let mut n = 0;
            loop {
                match Response::decode(&read_frame(&mut cur, RESPONSE_MAGIC).unwrap()).unwrap() {
                    Response::Chunk(p) => {
                        assert_eq!(p.len(), chunk);
                        got.extend(p);
                        n += 1;
                    }
                    Response::Verdict { exit_code, stdout } => {
                        assert_eq!(exit_code, 1);
                        assert!(stdout.len() <= chunk);
                        got.extend(stdout);
                        break;
                    }
                    r => panic!("{r:?}"),
                }
            }
            assert_eq!(cur.position() as usize, w.len());
            assert_eq!((n, got.len()), (parts, out.len()));
            assert_eq!(got, out);
        }
        let mut w = Vec::new();
        write_verdict(&mut w, 0, b"", true, 4).unwrap();
        assert_eq!(w, Response::encode_verdict(0, b""));
    }
}
