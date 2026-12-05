//! The client side of the kill API: one control request over the server's socket.

use lf_core::proto::{self, Request, Response};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Sends `req` and returns the server's final frame.
pub fn request(socket: &Path, req: &Request) -> io::Result<Response> {
    let mut s = UnixStream::connect(socket)?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.write_all(&req.encode())?;
    loop {
        let payload = proto::read_frame(&mut s, proto::RESPONSE_MAGIC)?;
        match Response::decode(&payload)? {
            Response::Heartbeat => continue,
            other => return Ok(other),
        }
    }
}

/// The text of a control answer, or an error for anything else.
pub fn text(socket: &Path, req: &Request) -> io::Result<String> {
    match request(socket, req)? {
        Response::Text(t) => Ok(t),
        Response::Error(e) => Err(io::Error::other(e)),
        other => Err(io::Error::other(format!("unexpected answer: {other:?}"))),
    }
}
