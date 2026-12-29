//! The complete list of things we can ask Docker, and parsers for the answers.

use crate::model::{Container, ContainerId, DockerUsage, LayerEntry};

/// Every request the program is able to make. All are GET.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Containers,
    ContainersWithSize,
    DiskUsage,
    /// Files changed in a container's own layer.
    Changes(ContainerId),
    /// Used only for the container's main pid.
    Inspect(ContainerId),
}

pub const WIRE_LEN: usize = 65;

impl Query {
    /// Fixed-size message sent to the broker: opcode, then 64 id bytes (zeros if unused).
    pub fn encode(&self) -> [u8; WIRE_LEN] {
        [0; WIRE_LEN]
    }
    /// Strict inverse of `encode`; anything else is `None`.
    pub fn decode(_wire: &[u8; WIRE_LEN]) -> Option<Self> {
        None
    }
    /// The exact HTTP/1.0 request bytes.
    pub fn http_request(&self) -> String {
        String::new()
    }
}

/// Split status line and headers from the body (HTTP/1.0, `Connection: close`; also accept
/// chunked bodies). Non-200 is an error carrying Docker's message.
pub fn parse_response(_raw: &[u8]) -> Result<Vec<u8>, String> {
    Err("not implemented".into())
}

pub fn parse_containers(_body: &[u8]) -> Result<Vec<Container>, String> {
    Err("not implemented".into())
}

pub fn parse_usage(_body: &[u8]) -> Result<DockerUsage, String> {
    Err("not implemented".into())
}

/// Main pid of a running container.
pub fn parse_pid(_body: &[u8]) -> Result<Option<u32>, String> {
    Err("not implemented".into())
}

/// Paths added or modified in the layer.
pub fn parse_changes(_body: &[u8]) -> Result<Vec<String>, String> {
    Err("not implemented".into())
}

/// Group changed paths into the largest folders. `size_of` returns allocated bytes of a regular
/// file, or `None` for folders and unreadable paths.
pub fn summarize_layer(
    _paths: &[String],
    _size_of: &mut dyn FnMut(&str) -> Option<u64>,
) -> Vec<LayerEntry> {
    Vec::new()
}
