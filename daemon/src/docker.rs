//! The complete list of things we can ask Docker, and parsers for the answers.

use crate::model::{Container, ContainerId, DockerUsage, ImageUse, LayerEntry, Mount, VolumeUse};
use serde_json::Value;
use std::collections::BTreeMap;

/// Every request the program is able to make. All are GET.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Containers,
    /// One container with its main pid and what it wrote into its own layer. With btrfs and ZFS,
    /// Docker finds that out by comparing every file of the container with its image.
    Measure(ContainerId),
    /// Only cheap where [`knows_image_sizes`] says so.
    Images,
    /// Docker adds up every file in every volume for this.
    Volumes,
    /// Files changed in a container's own layer. Costs as much as `Measure`.
    Changes(ContainerId),
    /// How Docker stores its data.
    Info,
}

pub const WIRE_LEN: usize = 65;

impl Query {
    /// Fixed-size message sent to the broker: opcode, then 64 id bytes (zeros if unused).
    pub fn encode(&self) -> [u8; WIRE_LEN] {
        let mut wire = [0; WIRE_LEN];
        wire[0] = match self {
            Self::Containers => 1,
            Self::Measure(_) => 2,
            Self::Images => 3,
            Self::Changes(_) => 4,
            Self::Info => 5,
            Self::Volumes => 6,
        };
        if let Self::Measure(id) | Self::Changes(id) = self {
            wire[1..].copy_from_slice(id.as_str().as_bytes());
        }
        wire
    }

    /// Strict inverse of encode; anything else is None.
    pub fn decode(wire: &[u8; WIRE_LEN]) -> Option<Self> {
        let id = || ContainerId::parse(std::str::from_utf8(&wire[1..]).ok()?);
        Some(match wire[0] {
            2 => Self::Measure(id()?),
            4 => Self::Changes(id()?),
            _ if wire[1..].iter().any(|&b| b != 0) => return None,
            1 => Self::Containers,
            3 => Self::Images,
            5 => Self::Info,
            6 => Self::Volumes,
            _ => return None,
        })
    }

    pub fn http_request(&self) -> String {
        let path = match self {
            Self::Containers => "/containers/json?all=1".into(),
            Self::Measure(id) => format!("/containers/{}/json?size=1", id.as_str()),
            // Older versions of Docker ignore `type` and would measure everything at once. The
            // version in the path makes them refuse instead.
            Self::Images => "/v1.44/system/df?type=image".into(),
            Self::Volumes => "/v1.44/system/df?type=volume".into(),
            Self::Changes(id) => format!("/containers/{}/changes", id.as_str()),
            Self::Info => "/info".into(),
        };
        format!("GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    }
}

fn unchunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let end = data.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&data[..end]).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        data = &data[end + 2..];
        if size == 0 {
            let complete = data == b"\r\n" || data.ends_with(b"\r\n\r\n");
            return complete.then_some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

/// Split status line and headers from the body. Non-200 is an error carrying Docker's message.
pub fn parse_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP headers")?;
    let mut lines = std::str::from_utf8(&raw[..end])
        .map_err(|_| "invalid HTTP headers")?
        .lines();
    let mut status = lines.next().unwrap_or_default().split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err("invalid HTTP version".into());
    }
    let code = status
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("invalid HTTP status")?;
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or("invalid HTTP header")?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            if !value.trim().eq_ignore_ascii_case("chunked") {
                return Err("unsupported transfer encoding".into());
            }
            chunked = true;
        } else if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err("duplicate body length".into());
            }
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "invalid body length")?,
            );
        }
    }
    let body = &raw[end + 4..];
    let body = if chunked {
        if length.is_some() {
            return Err("ambiguous Docker response length".into());
        }
        unchunk(body).ok_or("invalid chunked body")?
    } else {
        if length.is_some_and(|n| n != body.len()) {
            return Err("incorrect Docker response length".into());
        }
        body.to_vec()
    };
    if code != 200 {
        let msg = json(&body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        return Err(format!("Docker HTTP {code}: {msg}"));
    }
    Ok(body)
}

fn json(body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(body).map_err(|e| e.to_string())
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn list(v: &Value) -> Result<&[Value], String> {
    if v.is_null() || v.is_array() {
        Ok(array(v))
    } else {
        Err("expected a Docker list".into())
    }
}

fn string(v: &Value) -> String {
    v.as_str().unwrap_or_default().into()
}

pub fn parse_containers(body: &[u8]) -> Result<Vec<Container>, String> {
    Ok(list(&json(body)?)?
        .iter()
        .filter_map(|v| {
            let id = ContainerId::parse(v["Id"].as_str()?)?;
            let name = array(&v["Names"])
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim_start_matches('/'))
                .find(|s| !s.is_empty())
                .unwrap_or(&id.as_str()[..12])
                .to_owned();
            let mounts = array(&v["Mounts"])
                .iter()
                .filter_map(|m| {
                    Some(Mount {
                        kind: string(&m["Type"]),
                        source: string(&m["Source"]),
                        target: m["Destination"].as_str()?.to_owned(),
                        writable: m["RW"].as_bool().unwrap_or(false),
                    })
                })
                .collect();
            Some(Container {
                id,
                name,
                mounts,
                image: string(&v["Image"]),
                image_id: string(&v["ImageID"]),
                running: v["State"] == "running",
                status: string(&v["Status"]),
                layer_bytes: v["SizeRw"].as_u64(),
            })
        })
        .collect())
}

fn items<'a>(root: &'a Value, modern: &str, legacy: &str) -> &'a [Value] {
    let group = &root[modern];
    if group.is_object() {
        array(&group["Items"])
    } else {
        array(&root[legacy])
    }
}

pub fn parse_usage(body: &[u8]) -> Result<DockerUsage, String> {
    let v = json(body)?;
    if !v.is_object() {
        return Err("expected Docker disk usage".into());
    }
    let layers_bytes = v["ImageUsage"]["TotalSize"]
        .as_u64()
        .or_else(|| v["LayersSize"].as_u64());
    // Negative or absent reference counts mean unknown. Never present them as unused.
    let images = items(&v, "ImageUsage", "Images")
        .iter()
        .filter_map(|image| {
            let id = image["Id"].as_str()?.to_owned();
            let tag = array(&image["RepoTags"])
                .iter()
                .find_map(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            Some(ImageUse {
                id,
                tag,
                bytes: image["Size"].as_u64().unwrap_or_default(),
                shared_bytes: image["SharedSize"].as_u64().unwrap_or_default(),
                containers: image["Containers"].as_u64()?,
            })
        })
        .collect();
    let volumes = items(&v, "VolumeUsage", "Volumes")
        .iter()
        .filter_map(|volume| {
            let usage = &volume["UsageData"];
            Some(VolumeUse {
                name: volume["Name"].as_str()?.to_owned(),
                bytes: usage["Size"].as_u64().unwrap_or_default(),
                containers: usage["RefCount"].as_u64()?,
            })
        })
        .collect();
    Ok(DockerUsage {
        layers_bytes,
        images,
        volumes: Some(volumes),
    })
}

/// Main pid of a running container.
pub fn parse_pid(body: &[u8]) -> Result<Option<u32>, String> {
    let v = json(body)?;
    let state = &v["State"];
    if state["Running"] == false {
        return Ok(None);
    }
    Ok(state["Pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p > 0))
}

/// What a container wrote into its own layer.
pub fn parse_layer_bytes(body: &[u8]) -> Result<Option<u64>, String> {
    Ok(json(body)?["SizeRw"].as_u64())
}

/// Whether Docker can answer [`Query::Images`] without work, from its answer to [`Query::Info`].
/// Classic storage drivers wrote the sizes down when they downloaded the images. containerd's
/// store may look through every container for it, all in one go: never ask that.
pub fn knows_image_sizes(body: &[u8]) -> Result<bool, String> {
    let v = json(body)?;
    let driver = v["Driver"].as_str();
    let containerd = array(&v["DriverStatus"])
        .iter()
        .any(|pair| pair[0] == "driver-type" && string(&pair[1]).contains("snapshotter"));
    let classic = ["overlay2", "btrfs", "zfs", "fuse-overlayfs", "vfs"];
    Ok(!containerd && driver.is_some_and(|d| classic.contains(&d)))
}

/// Why something could not be measured.
#[derive(Debug, PartialEq, Eq)]
pub enum Trouble {
    /// Somebody pressed Stop, so Docker was not asked.
    Stopped,
    /// The container was removed meanwhile.
    Gone,
    /// Docker answered, but not with a result.
    Failed(String),
    /// The server or Docker had other work to do for so long that we gave up.
    GaveWay(String),
    /// Docker did not answer. It may still be busy with the request, so do not add another one.
    Broken(String),
}

pub const TOO_LARGE: &str = "the answer from Docker is too large";

impl From<String> for Trouble {
    fn from(e: String) -> Self {
        if e.starts_with("Docker HTTP 404:") {
            Self::Gone
        } else if e.starts_with("Docker HTTP ") || e == TOO_LARGE {
            Self::Failed(e)
        } else {
            Self::Broken(e)
        }
    }
}

fn safe_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|p| {
        p.split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
    })
}

/// Paths added or modified in the layer.
pub fn parse_changes(body: &[u8]) -> Result<Vec<String>, String> {
    // There can be half a million, for which general JSON values take hundreds of megabytes.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Change {
        path: String,
        kind: u8,
    }
    let changes: Option<Vec<Change>> = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let added_or_modified = |c: &Change| c.kind <= 1 && safe_path(&c.path);
    Ok(changes
        .into_iter()
        .flatten()
        .filter(added_or_modified)
        .map(|c| c.path)
        .collect())
}

/// Group changed paths into the largest folders. A missing size may be a directory or a stopped container.
pub fn summarize_layer(
    paths: &[String],
    size_of: &mut dyn FnMut(&str) -> Option<u64>,
) -> Vec<LayerEntry> {
    let mut paths: Vec<_> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| safe_path(p))
        .collect();
    paths.sort_unstable();
    paths.dedup();
    // Docker reports modified ancestors too, even when only a descendant changed.
    let mut groups = BTreeMap::new();
    for &path in &paths {
        let prefix = format!("{path}/");
        let first = paths.partition_point(|p| *p < prefix.as_str());
        if paths
            .get(first)
            .is_some_and(|child| child.starts_with(&prefix))
        {
            continue;
        }
        let folder = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let group = if folder.is_empty() {
            path
        } else {
            &folder[..folder
                .match_indices('/')
                .nth(2)
                .map_or(folder.len(), |(i, _)| i)]
        };
        let entry = groups.entry(group).or_insert_with(|| LayerEntry {
            path: group.into(),
            ..LayerEntry::default()
        });
        entry.files += 1;
        if let Some(n) = size_of(path) {
            entry.bytes = Some(entry.bytes.unwrap_or_default().saturating_add(n));
        }
    }
    let mut result: Vec<_> = groups.into_values().collect();
    result.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(b.files.cmp(&a.files)));
    result.truncate(25);
    result
}

#[cfg(test)]
pub(crate) fn seeded_bytes(mut seed: u32) -> impl Iterator<Item = u8> {
    std::iter::repeat_with(move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 24) as u8
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_is_closed_and_strict() {
        let id = ContainerId::parse(&"a".repeat(64)).unwrap();
        for q in [
            Query::Containers,
            Query::Measure(id.clone()),
            Query::Images,
            Query::Volumes,
            Query::Changes(id),
            Query::Info,
        ] {
            let mut w = q.encode();
            assert_eq!(Query::decode(&w), Some(q.clone()));
            let request = q.http_request();
            assert!(request.starts_with("GET /"));
            assert!(request.ends_with(" HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"));
            w[64] = b'\n';
            assert_eq!(Query::decode(&w), None);
        }
        assert_eq!(Query::decode(&[0; 65]), None);
    }

    #[test]
    fn decode_http() {
        assert_eq!(
            parse_response(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap(),
            b"abc"
        );
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\ntRansfer-Encoding: Chunked\r\n\r\n2;ext\r\nab\r\n1\r\nc\r\n0\r\n\r\n").unwrap(),b"abc");
        assert!(
            parse_response(b"HTTP/1.0 404 Not Found\r\n\r\n{\"message\":\"gone\"}")
                .unwrap_err()
                .contains("gone")
        );
        for bad in [
            b"".as_slice(),
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nx",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n",
        ] {
            assert!(parse_response(bad).is_err());
        }
    }

    #[test]
    fn containers_and_state() {
        let body = json!([{"Id":"1".repeat(64),"State":"running","Names":null},
            {"Id":"2".repeat(64),"Names":["/test"],"SizeRw":0,"Mounts":[{"Destination":"/data","RW":true}]},{"Id":"bad"}]);
        let c = parse_containers(body.to_string().as_bytes()).unwrap();
        assert_eq!(c.len(), 2);
        assert!(c[0].running && c[0].mounts.is_empty());
        assert_eq!(c[0].name, "111111111111");
        assert_eq!(c[0].layer_bytes, None);
        assert_eq!(c[1].name, "test");
        assert_eq!(c[1].layer_bytes, Some(0));
        assert!(c[1].mounts[0].writable);
        assert!(parse_containers(b"null").unwrap().is_empty());
        assert_eq!(parse_pid(br#"{"State":{"Pid":234}}"#), Ok(Some(234)));
        assert_eq!(
            parse_pid(br#"{"State":{"Pid":234,"Running":false}}"#),
            Ok(None)
        );
    }

    #[test]
    fn image_sizes_are_only_asked_for_where_that_is_known_to_be_cheap() {
        let classic = json!([["Backing Filesystem", "btrfs"], ["Btrfs", ""]]);
        let containerd = json!([["driver-type", "io.containerd.snapshotter.v1"]]);
        for (driver, status, known) in [
            ("btrfs", &classic, true),
            ("zfs", &json!(null), true),
            ("overlay2", &classic, true),
            ("overlayfs", &containerd, false),
            ("btrfs", &containerd, false),
            ("zfs", &containerd, false),
            ("overlayfs", &json!(null), false),
            ("something new", &classic, false),
        ] {
            let body = json!({"Driver": driver, "DriverStatus": status}).to_string();
            assert_eq!(knows_image_sizes(body.as_bytes()), Ok(known), "{body}");
        }
        assert_eq!(knows_image_sizes(b"{}"), Ok(false));
        assert_eq!(parse_layer_bytes(br#"{"SizeRw":5}"#), Ok(Some(5)));
        assert_eq!(parse_layer_bytes(br#"{"SizeRw":-1}"#), Ok(None));
        assert_eq!(parse_layer_bytes(b"{}"), Ok(None));
    }

    #[test]
    fn only_silence_from_docker_ends_everything() {
        let of = |s: &str| Trouble::from(s.to_owned());
        assert_eq!(of("Docker HTTP 404: No such container"), Trouble::Gone);
        assert!(matches!(of("Docker HTTP 500: oops"), Trouble::Failed(_)));
        assert!(matches!(of(TOO_LARGE), Trouble::Failed(_)));
        assert!(matches!(of("timed out"), Trouble::Broken(_)));
    }

    #[test]
    fn usage_schemas_and_unknown_refcounts() {
        let images = json!([{"Id":"i","RepoTags":null,"Size":42,"SharedSize":1,"Containers":0},{"Id":"unknown","Containers":-1}]);
        let volumes = json!([{"Name":"v","UsageData":{"Size":30,"RefCount":1}},{"Name":"missing"}]);
        let old = json!({"LayersSize":42,"Images":images,"Volumes":volumes,"BuildCache":[{"Size":2},{"Size":5}]});
        let new = json!({"ImageUsage":{"TotalSize":42,"Items":images},"VolumeUsage":{"Items":volumes},"BuildCacheUsage":{"TotalSize":7,"Items":null}});
        let d = parse_usage(old.to_string().as_bytes()).unwrap();
        assert_eq!(d, parse_usage(new.to_string().as_bytes()).unwrap());
        assert_eq!(d.layers_bytes, Some(42));
        assert_eq!(d.images.len(), 1);
        let volumes = d.volumes.unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].containers, 1);
    }

    #[test]
    fn layer_leaves_only() {
        let mut changes=parse_changes(br#"[{"Path":"/config","Kind":0},{"Path":"/config/transcodes","Kind":0},{"Path":"/config/transcodes/x","Kind":1},{"Path":"/../escape","Kind":1},{"Path":"/gone","Kind":2}]"#).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(parse_changes(b"null"), Ok(vec![]));
        assert!(parse_changes(br#"{"message":"x"}"#).is_err());
        changes.push("/config/transcodes/x".into());
        changes.push("/config/transcodes/y".into());
        let result = summarize_layer(&changes, &mut |_| Some(10));
        assert_eq!(
            result,
            [LayerEntry {
                path: "/config/transcodes".into(),
                files: 2,
                bytes: Some(20)
            }]
        );
        changes.extend((0..30).map(|i| format!("/folder{i}/a")));
        let stopped = summarize_layer(&changes, &mut |_| None);
        assert_eq!(stopped.len(), 25);
        assert_eq!(stopped[0].bytes, None);
    }

    #[test]
    fn seeded_wire_roundtrip_and_mutations() {
        let mut rng = seeded_bytes(35);
        for _ in 0..512 {
            let id: String = rng
                .by_ref()
                .take(64)
                .map(|b| char::from(b"0123456789abcdef"[usize::from(b % 16)]))
                .collect();
            let id = ContainerId::parse(&id).unwrap();
            for query in [Query::Measure(id.clone()), Query::Changes(id)] {
                let mut wire = query.encode();
                assert_eq!(Query::decode(&wire), Some(query));
                let i = usize::from(rng.next().unwrap()) % WIRE_LEN;
                wire[i] = rng.next().unwrap();
                if let Some(decoded) = Query::decode(&wire) {
                    assert_eq!(decoded.encode(), wire);
                } else {
                    assert!(i == 0 || !matches!(wire[i],b'0'..=b'9'|b'a'..=b'f'));
                }
            }
        }
    }
}
