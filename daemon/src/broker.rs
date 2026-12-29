//! The only code that talks to Docker, in a process that can do nothing else.
//!
//! Wire format: request = [`docker::WIRE_LEN`] bytes. Reply = status byte (0 ok, 1 error),
//! little-endian u32 length, then that many bytes.

use crate::docker::{self, Query};
use crate::sandbox::{self, Role};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

const SOCKET: &str = "/var/run/docker.sock";
const MAX_REPLY: u64 = 16 << 20;
/// Our own process is gone, which says nothing about Docker.
pub const GONE: &str = "Docker broker is gone";
/// Measuring one large container can take minutes with btrfs or ZFS.
const TIMEOUT: Duration = Duration::from_secs(600);

/// Body of the broker process. Returns when the daemon goes away.
pub fn serve(mut daemon: UnixStream) {
    if let Err(e) = sandbox::lock_down(Role::Broker {
        docker_gid: docker_gid(),
    }) {
        eprintln!("broker refused to start: {e}");
        return;
    }
    let mut wire = [0; docker::WIRE_LEN];
    while daemon.read_exact(&mut wire).is_ok() {
        let result = match Query::decode(&wire) {
            Some(query) => ask_docker(&query).map_err(|e| e.to_string()),
            None => Err("unknown request".into()),
        };
        let (status, body) = match result {
            Ok(body) => (0, body),
            Err(e) => (1, e.into_bytes()),
        };
        let len = (body.len() as u32).to_le_bytes();
        let sent = daemon
            .write_all(&[status])
            .and_then(|()| daemon.write_all(&len));
        if sent.and_then(|()| daemon.write_all(&body)).is_err() {
            return;
        }
    }
}

fn docker_gid() -> Option<u32> {
    if let Ok(meta) = std::fs::metadata(SOCKET) {
        return Some(meta.gid());
    }
    // Docker is not up yet: use the group it will create the socket with.
    let groups = std::fs::read_to_string("/etc/group").ok()?;
    let line = groups.lines().find(|l| l.starts_with("docker:"))?;
    line.split(':').nth(2)?.parse().ok()
}

fn ask_docker(query: &Query) -> io::Result<Vec<u8>> {
    let mut socket = UnixStream::connect(SOCKET)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    socket.write_all(query.http_request().as_bytes())?;
    let mut reply = Vec::new();
    socket.take(MAX_REPLY + 1).read_to_end(&mut reply)?;
    if reply.len() as u64 > MAX_REPLY {
        return Err(io::Error::other(docker::TOO_LARGE));
    }
    Ok(reply)
}

/// The daemon's end of the connection.
pub struct Client {
    broker: UnixStream,
}

impl Client {
    pub fn new(broker: UnixStream) -> Self {
        Self { broker }
    }

    /// Send one query and return the decoded HTTP body.
    pub fn ask(&mut self, query: &Query) -> Result<Vec<u8>, String> {
        let gone = |e: io::Error| format!("{GONE}: {e}");
        self.broker.write_all(&query.encode()).map_err(gone)?;
        let mut head = [0; 5];
        self.broker.read_exact(&mut head).map_err(gone)?;
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        if u64::from(len) > MAX_REPLY {
            return Err("oversized reply from the Docker broker".into());
        }
        let mut body = vec![0; len as usize];
        self.broker.read_exact(&mut body).map_err(gone)?;
        match head[0] {
            0 => docker::parse_response(&body),
            _ => Err(String::from_utf8_lossy(&body).into_owned()),
        }
    }
}

/// Inode and change time of its socket.
pub type DockerId = (u64, i64, i64);

/// Something if Docker's socket exists, i.e. the service is enabled. Docker makes a new socket
/// whenever it starts, so another value means another Docker.
pub fn docker_id() -> Option<DockerId> {
    let meta = std::fs::metadata(SOCKET).ok()?;
    Some((meta.ino(), meta.ctime(), meta.ctime_nsec()))
}
