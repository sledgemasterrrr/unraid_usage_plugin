//! Local request handling: one line in, one JSON document out.
//!
//! `GET /path?query` reads. `POST /path?query` asks for a rescan or refresh; that is all it can do.

use crate::app::{now, App};
use crate::history::{day_range, named_range, Range};
use crate::library::{self, Search, Sort};
use crate::sys;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

const MAX_REQUEST: usize = 8192;
/// Threads answering requests, so one slow client cannot block the others.
pub const WORKERS: usize = 3;
const READ_TIME: Duration = Duration::from_secs(3);
const WRITE_TIME: Duration = Duration::from_secs(15);
const MAX_POINTS: usize = 180;

pub fn serve(app: &App, listener: &UnixListener) {
    for stream in listener.incoming() {
        match stream {
            // A broken client only affects itself.
            Ok(stream) => drop(answer(app, stream)),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// One line within `limit` seconds in total, however slowly it arrives.
fn read_line(mut stream: &UnixStream, limit: Duration) -> std::io::Result<String> {
    let deadline = Instant::now() + limit;
    let mut line = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        stream.set_read_timeout(Some(time_left(deadline)?))?;
        let n = stream.read(&mut chunk)?;
        let end = chunk[..n].iter().position(|&b| b == b'\n');
        line.extend_from_slice(&chunk[..end.unwrap_or(n)]);
        if line.len() > MAX_REQUEST || (n == 0 && end.is_none()) {
            return Err(ErrorKind::InvalidData.into());
        }
        if end.is_some() {
            return String::from_utf8(line).map_err(Error::other);
        }
    }
}

fn time_left(deadline: Instant) -> std::io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ErrorKind::TimedOut.into());
    }
    Ok(left)
}

fn answer(app: &App, mut stream: UnixStream) -> std::io::Result<()> {
    let line = read_line(&stream, READ_TIME)?;
    let reply = handle(app, line.trim_end()).unwrap_or_else(|e| json!({ "error": e }));
    let deadline = Instant::now() + WRITE_TIME;
    for part in reply.to_string().as_bytes().chunks(64 << 10) {
        stream.set_write_timeout(Some(time_left(deadline)?))?;
        stream.write_all(part)?;
    }
    Ok(())
}

struct Params(HashMap<String, String>);

impl Params {
    fn parse(query: &str) -> Self {
        let pair = |p: &str| {
            let (k, v) = p.split_once('=')?;
            Some((decode(k), decode(v)))
        };
        Self(query.split('&').filter_map(pair).collect())
    }
    fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|s| s.trim()).filter(|s| !s.is_empty())
    }
    fn number(&self, key: &str) -> Option<i64> {
        self.text(key)?.parse().ok()
    }
    fn size(&self, key: &str) -> Option<u64> {
        u64::try_from(self.number(key)?).ok()
    }
    /// `range=today|week|month|year|24h`, `first` and `last` (dates, on the server's calendar),
    /// or `from` and `to` (seconds).
    fn range(&self) -> Result<Range, String> {
        let now = now();
        if let (Some(first), Some(last)) = (self.text("first"), self.text("last")) {
            return day_range(first, last, &sys::utc_offset)
                .ok_or("choose a first day that is not after the last".into());
        }
        match (self.text("range"), self.number("from"), self.number("to")) {
            (Some("24h"), ..) => Ok(Range {
                from: now - 86_400,
                to: now + 1,
            }),
            (Some(name), ..) => {
                named_range(name, now, &sys::utc_offset).ok_or("unknown range".into())
            }
            (None, Some(from), Some(to)) if 0 <= from && from < to && to <= now + 366 * 86_400 => {
                Ok(Range { from, to })
            }
            _ => Err("give a range, or from and to".into()),
        }
    }
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).filter(|_| b[i] == b'%');
        let byte = hex
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(byte.unwrap_or(if b[i] == b'+' { b' ' } else { b[i] }));
        i += if byte.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn handle(app: &App, request: &str) -> Result<Value, String> {
    let (method, target) = request.split_once(' ').ok_or("bad request")?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let p = Params::parse(query);
    match (method, path) {
        ("GET", "/status") => Ok(status(app)),
        ("GET", "/summary") => Ok(summary(app)),
        ("GET", "/report") => report(app, &p),
        ("GET", "/container") => {
            let name = p.text("name").ok_or("name is missing")?;
            Ok(json!({ "points": app.state().history.container_points(name, p.range()?) }))
        }
        ("GET", "/tree") => {
            let scans = app.state().scans.clone();
            Ok(json!(library::list(&scans, p.text("path").unwrap_or(""))))
        }
        ("GET", "/files") => Ok(files(app, &p)),
        ("GET", "/docker") => {
            let mut out = json!(app.state().docker);
            out["job"] = app.docker_job().into();
            Ok(out)
        }
        ("POST", "/scan") => {
            app.request_scan(p.text("wake") == Some("1"));
            Ok(json!({ "ok": true }))
        }
        ("POST", "/docker") => {
            // A page from before an update sends neither, and has not warned anybody.
            match (p.text("start"), p.text("stop")) {
                (Some("1"), None) => app.request_docker(false),
                (None, Some("1")) => app.request_docker(true),
                _ => return Err("Usage Lens was updated. Please reload this page.".into()),
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err("unknown request".into()),
    }
}

fn status(app: &App) -> Value {
    let state = app.state();
    let now = now();
    let scans: Value = state
        .scans
        .iter()
        .map(|(disk, s)| {
            let next = app.config.next_scan(s.finished, sys::utc_offset(now));
            let row = json!({
                "finished": s.finished, "seconds": s.seconds, "files": s.root.files,
                "bytes": s.root.bytes, "unreadable": s.unreadable, "next": next,
                "incomplete": s.incomplete,
            });
            (disk.clone(), row)
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    json!({
        "version": option_env!("USAGELENS_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        "now": now,
        "offset": sys::utc_offset(now),
        "offsets": sys::offset_changes(now - 6 * 366 * 86_400, now + 86_400, &sys::utc_offset),
        "started": app.started,
        "since": state.history.since,
        // The daemon exits if the kernel lock cannot be proven, so answering at all means locked.
        "locked": true,
        "limited": sys::is_limited(&app.roots),
        "storage": state.storage,
        "storage_error": state.storage_error,
        "scans": scans,
        "scan": state.scan,
        "config": app.config,
    })
}

/// Everything the dashboard tile needs, in one cheap call.
fn summary(app: &App) -> Value {
    let state = app.state();
    let now = now();
    let change = |name| named_range(name, now, &sys::utc_offset).map(|r| state.history.change(r));
    let today = named_range("today", now, &sys::utc_offset).unwrap_or(Range {
        from: now - 86_400,
        to: now + 1,
    });
    let mut top = state.history.report(today, 1).containers;
    top.truncate(3);
    let (size, free) = state
        .storage
        .disks
        .iter()
        .fold((0, 0), |(s, f), d| (s + d.size, f + d.free));
    let urgent = state
        .docker
        .findings
        .iter()
        .filter(|f| f.severity != crate::model::Severity::Info)
        .count();
    json!({
        "now": now,
        "offset": sys::utc_offset(now),
        "since": state.history.since,
        "today": change("today"), "week": change("week"),
        "month": change("month"), "year": change("year"),
        "size": size, "used": size - free.min(size),
        "top": top,
        "problems": urgent,
        "mover": state.storage.mover_running,
    })
}

fn report(app: &App, p: &Params) -> Result<Value, String> {
    let range = p.range()?;
    let state = app.state();
    let mut out = json!(state.history.report(range, MAX_POINTS));
    out["folders"] = json!(state.history.folder_growth(range).map(|mut growth| {
        growth.rows.truncate(50);
        growth
    }));
    Ok(out)
}

fn files(app: &App, p: &Params) -> Value {
    let now = now();
    let days = |key| {
        p.number(key)
            .filter(|d| (0..100_000).contains(d))
            .map(|d| now - d * 86_400)
    };
    let query = Search {
        min: p.size("min").unwrap_or(0),
        max: p.size("max"),
        text: p.text("text").unwrap_or("").to_owned(),
        disk: p.text("disk").map(str::to_owned),
        under: p.text("under").map(str::to_owned),
        older_than: days("older_days"),
        newer_than: days("newer_days"),
        sort: match p.text("sort") {
            Some("oldest") => Sort::Oldest,
            Some("newest") => Sort::Newest,
            _ => Sort::Largest,
        },
        limit: p.size("limit").unwrap_or(200).min(2000) as usize,
    };
    let (scans, disks) = {
        let state = app.state();
        (state.scans.clone(), state.storage.disks.len())
    };
    let mut out = json!(library::search(&scans, &query));
    out["scanned"] = json!(scans.len());
    out["disks"] = json!(disks);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, history::History, model::Roots};

    fn app() -> App {
        App::new(Config::default(), Roots::default(), History::default())
    }

    #[test]
    fn every_route_answers_on_an_empty_system() {
        let app = app();
        for path in [
            "/status",
            "/summary",
            "/report?range=week",
            "/tree?path=a%2Fb",
            "/files?min=10",
            "/docker",
            "/container?name=x&from=1&to=2",
            "/report?first=2026-02-28&last=2026-03-01",
        ] {
            handle(&app, &format!("GET {path}")).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    #[test]
    fn nonsense_is_an_error_not_a_crash() {
        let app = app();
        for line in [
            "",
            "GET",
            "GET /nope",
            "DELETE /files",
            "POST /files",
            "GET /scan",
            "GET /report",
            "GET /report?from=5&to=1",
            "GET /report?first=2026-03-01&last=2026-02-28",
            "GET /report?first=2026-02-30&last=2026-03-28",
            "GET /report?from=-9223372036854775808&to=9223372036854775807",
            "GET /report?range=%ff%",
            "GET /container",
        ] {
            assert!(handle(&app, line).is_err(), "{line}");
        }
        handle(
            &app,
            "GET /files?min=-1&max=99999999999999999999&older_days=9223372036854775807&limit=-5",
        )
        .unwrap();
    }

    #[test]
    fn slow_or_endless_requests_are_cut_off() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(b"GET /sta").unwrap();
        let started = Instant::now();
        assert!(read_line(&ours, Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        theirs.write_all(b"tus\nrest").unwrap();
        assert_eq!(read_line(&ours, READ_TIME).unwrap(), "tus");
        let writer = std::thread::spawn(move || theirs.write_all(&vec![b'a'; 100_000]));
        assert!(read_line(&ours, READ_TIME).is_err());
        drop(ours);
        let _ = writer.join();
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(decode("a%20b+c%2"), "a b c%2");
        assert_eq!(decode("%C3%A9%zz"), "é%zz");
    }
}
