// @s5d:component comp.headset-dictation
//! Who may start a dictation: a program that can read the token file of this
//! user. Without it any web page could turn the microphone on with one POST to
//! the loopback port.

use std::io::Write;
use std::net::TcpStream;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde_json::json;

pub const FILE: &str = "server.json";

/// A new random token for one server start.
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// The port of another server that the file names and that still answers.
fn other_server(path: &Path, own_port: u16) -> Option<u16> {
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let port = u16::try_from(file["port"].as_u64()?).ok()?;
    (port != own_port && TcpStream::connect(("127.0.0.1", port)).is_ok()).then_some(port)
}

/// Tell the button app the port and the token. A server that was started on
/// another port for a check does not take the button from the running one. The file is replaced in one
/// step and only its owner can read it (`tempfile` creates it with mode 0600).
pub fn publish(dir: &Path, port: u16, token: &str) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let path = dir.join(FILE);
    if let Some(other) = other_server(&path, port) {
        bail!("the server on port {other} has the button");
    }
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(json!({ "port": port, "token": token }).to_string().as_bytes())?;
    file.persist(&path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// Does the `Authorization` header carry the token? Takes the same time
/// wherever the first wrong character is.
pub fn allows(header: Option<&str>, token: &str) -> bool {
    let Some(given) = header.and_then(|h| h.strip_prefix("Bearer ")) else { return false };
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}
