//! The Libri core's log, read as one of its clients (its design:
//! docs/core-design.md in the Libri repository, "The first add-on client").
//!
//! Each pass reads `GET /v1/events?deltas=false` past the cursor stored last
//! time, on the core's clients' socket, holding a credential with the `read`
//! scope. Every whole item arrives once, in order, and its id is its uid, so
//! the cursor goes in state.db (`core_cursors`) after the memories commit, as
//! a file's position does: a crash re-reads a page and the uid check drops
//! the repeats. The two cannot share one commit, as each memory is a
//! database of its own.
//!
//! The log also carries each session's record. hippo2 keeps them in state.db
//! (`core_sessions`): a session started `ephemeral` is left out, and a
//! session's `handle` is the harness's own id for it, so the harness's files
//! for a session the core runs (a Claude Code transcript) are left out by
//! the file readers and its turns are filed once, from here.
//!
//! Where: the socket is HIPPO2_LIBRI_CORE_SOCKET, by default
//! libri-core/client.sock in $XDG_RUNTIME_DIR, else in /run/user/UID, as
//! the core's own runtime folder is. The token is in the file
//! HIPPO2_LIBRI_CORE_TOKEN_FILE, by default $HIPPO2_HOME/libri-core.token;
//! the reader is on only where that file is. The owner makes one with
//! `libri credential add hippo2 --scope read`.

use crate::ingest::{Record, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// The harness name this reader files under.
pub const HARNESS: &str = "libri-core";

/// Events read at once: each page is committed before the next is read.
pub const PAGE: usize = 1000;

/// Maximum HTTP response body accepted from libri-core (32 MiB).
const MAX_BODY: usize = 32 << 20;
/// Maximum HTTP status/header/chunk-size line length (16 KiB).
const MAX_LINE: u64 = 16 << 10;

pub struct Core {
    pub socket: PathBuf,
    token: String,
}

/// A session's record, as far as hippo2 needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub handle: Option<String>,
    pub ephemeral: bool,
    pub cwd: String,
    pub memory: Option<String>,
}

/// What one event means to hippo2.
pub enum Event {
    /// A session's record, as created or updated.
    Session(String, Session),
    /// A whole item of a session, at a stored time.
    Item { session: String, date: String, item: Value },
    /// Events the core no longer keeps were passed over; the stream
    /// resumes after them. What they held is not in memory.
    Gap(Value),
}

impl Core {
    pub fn new(socket: PathBuf, token: String) -> Core {
        Core { socket, token }
    }

    /// The core this host's settings name, or None where hippo2 has no token
    /// for one.
    pub fn discover() -> Option<Core> {
        let token_file = std::env::var_os("HIPPO2_LIBRI_CORE_TOKEN_FILE").map(PathBuf::from).unwrap_or_else(|| crate::store::home().join("libri-core.token"));
        let token = std::fs::read_to_string(token_file).ok()?.trim().to_owned();
        let socket = std::env::var_os("HIPPO2_LIBRI_CORE_SOCKET").map(PathBuf::from).or_else(|| Some(runtime()?.join("libri-core/client.sock")))?;
        (!token.is_empty()).then_some(Core { socket, token })
    }

    /// The events after `cursor` (from the log's start without one), at
    /// most a page, each with its own cursor and what it means to hippo2, if
    /// anything. A cursor is opaque: it is kept and handed back as given.
    pub fn read(&self, cursor: Option<&str>) -> Result<Vec<(String, Option<Event>)>, String> {
        let since = cursor.map(|c| format!("&since={}", escape(c))).unwrap_or_default();
        let body = self.get(&format!("/v1/events?deltas=false&limit={PAGE}{since}"))?;
        let mut out = Vec::new();
        for line in body.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let event: Value = serde_json::from_slice(line).map_err(|e| format!("an event that is not JSON: {e}"))?;
            let at = event["cursor"].as_str().ok_or("an event without a cursor")?.to_owned();
            out.push((at, meaning(&event)));
        }
        Ok(out)
    }

    /// A session's `labels.memory` from the core itself (`GET /v1/sessions/{id}`),
    /// with a short timeout so an unreachable core does not stall startup.
    pub fn session_memory(&self, id: &str) -> Option<String> {
        let body = self.get_with_timeout(&format!("/v1/sessions/{}", escape(id)), Duration::from_secs(2)).ok()?;
        let value: Value = serde_json::from_slice(&body).ok()?;
        let record = value.get("session").unwrap_or(&value);
        memory_label(record)
    }

    /// A GET on the socket, as HTTP/1.1 with the connection closed after it.
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        self.get_with_timeout(path, Duration::from_secs(30))
    }

    fn get_with_timeout(&self, path: &str, timeout: Duration) -> Result<Vec<u8>, String> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| format!("{}: {e}", self.socket.display()))?;
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", self.token);
        stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        read_bounded_line(&mut reader, &mut status)?;
        let code: u16 = status.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| format!("not an HTTP answer: {}", status.trim()))?;
        let mut chunked = false;
        loop {
            let mut header = String::new();
            let n = read_bounded_line(&mut reader, &mut header)?;
            let header = header.trim_end();
            if n == 0 || header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
            {
                chunked = true;
            }
        }
        let body = read_http_body(&mut reader, chunked, MAX_BODY)?;
        if code != 200 {
            let failure: Value = serde_json::from_slice(&body).unwrap_or_default();
            return Err(format!("{code}: {}", failure["error"]["message"].as_str().unwrap_or("")));
        }
        Ok(body)
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, out: &mut String) -> Result<usize, String> {
    let n = reader.by_ref().take(MAX_LINE).read_line(out).map_err(|e| e.to_string())?;
    if n > 0 && !out.ends_with('\n') && n as u64 >= MAX_LINE {
        return Err(format!("HTTP header line exceeds {MAX_LINE} bytes"));
    }
    Ok(n)
}

fn read_http_body<R: BufRead>(reader: &mut R, chunked: bool, max_body: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            let n = read_bounded_line(reader, &mut size_line)?;
            if n == 0 {
                return Err("unexpected EOF reading chunk size".into());
            }
            let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or(""), 16).map_err(|_| "a chunk without a size")?;
            if size == 0 {
                break;
            }
            let new_len = body
                .len()
                .checked_add(size)
                .filter(|&total| total <= max_body)
                .ok_or_else(|| format!("response body exceeds {max_body} bytes"))?;
            let start = body.len();
            body.resize(new_len + 2, 0);
            reader.read_exact(&mut body[start..]).map_err(|e| e.to_string())?;
            if &body[new_len..] != b"\r\n" {
                return Err("malformed chunk framing".into());
            }
            body.truncate(new_len);
        }
    } else {
        let cap = (max_body as u64).saturating_add(1);
        reader.by_ref().take(cap).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if body.len() > max_body {
            return Err(format!("response body exceeds {max_body} bytes"));
        }
    }
    Ok(body)
}

/// The account's runtime folder: `$XDG_RUNTIME_DIR`, else `/run/user/UID` on
/// Linux or `/tmp/run-UID` on other Unix systems (matching `libri-core`).
fn runtime() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid is a read-only POSIX syscall with no pointer arguments.
    let uid = unsafe { geteuid() };
    #[cfg(target_os = "linux")]
    {
        Some(PathBuf::from(format!("/run/user/{uid}")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(PathBuf::from(format!("/tmp/run-{uid}")))
    }
}

/// A query value with every byte outside the unreserved set escaped.
fn escape(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn memory_label(record: &Value) -> Option<String> {
    record["labels"]["memory"]
        .as_str()
        .map(|m| m.trim().to_lowercase())
        .filter(|m| crate::store::valid_name(m))
}

fn session(record: &Value) -> Option<Session> {
    Some(Session {
        handle: record["handle"].as_str().map(str::to_owned),
        ephemeral: record["ephemeral"].as_bool().unwrap_or(false),
        cwd: record["cwd"].as_str()?.to_owned(),
        memory: memory_label(record),
    })
}

/// A session's record, a whole item or a gap; None for any other event.
fn meaning(event: &Value) -> Option<Event> {
    match event["type"].as_str()? {
        "session.created" | "session.updated" => {
            let record = &event["record"];
            Some(Event::Session(record["id"].as_str()?.to_owned(), session(record)?))
        }
        "item.completed" => Some(Event::Item {
            session: event["session"].as_str()?.to_owned(),
            date: crate::time::parse(event["at"].as_str()?)?,
            item: event["item"].clone(),
        }),
        "gap" => Some(Event::Gap(event.clone())),
        _ => None,
    }
}

/// An item as records: a message's text, or a tool call and its output.
/// Reasoning and the harness's notices are left out, as the file readers
/// leave out thinking and bookkeeping, and so are the calls a harness's own
/// subagent made, as their sessions are.
///
/// A user message is the person's own only when the owner or a credential
/// sent it. One another session sent is filed as `from`, with the sender
/// named. A child's report of its turn is filed as `report`, naming the
/// child and the turn, without its text: that is the child's last message,
/// filed already under the child.
pub fn records(session: &str, date: &str, item: &Value, out: &mut Vec<Record>) {
    let Some(id) = item["id"].as_str() else { return };
    let message = |n: usize, kind: &'static str, text: String| Message {
        uid: format!("{id}:{n}"),
        harness: HARNESS,
        session: session.to_owned(),
        kind,
        date: date.to_owned(),
        text,
    };
    match item["kind"].as_str() {
        Some("message") => {
            let text = item["text"].as_str().unwrap_or("");
            let origin = &item["origin"];
            let (kind, text) = match (item["role"].as_str(), origin["kind"].as_str()) {
                (Some("user"), Some("session")) => ("from", format!("From the session {}:\n\n{text}", origin["id"].as_str().unwrap_or("?"))),
                (Some("user"), Some("report")) => (
                    "report",
                    format!("The session {} reported the end of its turn {}.", origin["session"].as_str().unwrap_or("?"), origin["turn"].as_str().unwrap_or("?")),
                ),
                (Some("user"), _) => ("user", text.to_owned()),
                _ => ("talk", text.to_owned()),
            };
            out.push(Record::new(message(0, kind, text)));
        }
        Some("tool_call") if item["parent"].is_null() => {
            let name = item["name"].as_str().unwrap_or("");
            out.push(tool_record(message(0, "tool", format!("{name} {}", item["input"])), name, &item["input"]));
            out.push(Record::new(message(1, "result", item["output"].as_str().unwrap_or("").to_owned())));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_messages_and_tool_calls_and_leaves_out_the_rest() {
        let mut out = Vec::new();
        let at = "2026-11-18T12:00:00";
        records("ses_1", at, &json!({"id": "itm_1", "kind": "message", "role": "user", "text": "hello", "origin": {"kind": "owner"}}), &mut out);
        records("ses_1", at, &json!({"id": "itm_2", "kind": "message", "role": "agent", "text": "hi"}), &mut out);
        records("ses_1", at, &json!({"id": "itm_3", "kind": "reasoning", "text": "hmm"}), &mut out);
        records("ses_1", at, &json!({"id": "itm_4", "kind": "tool_call", "name": "memory_use", "input": {"name": "tutor"}, "output": "ok", "status": "completed"}), &mut out);
        records("ses_1", at, &json!({"id": "itm_5", "kind": "tool_call", "name": "shell", "input": {}, "output": "", "status": "completed", "parent": "itm_4"}), &mut out);
        records("ses_1", at, &json!({"id": "itm_6", "kind": "notice", "text": "compacted"}), &mut out);
        records("ses_1", at, &json!({"id": "itm_7", "kind": "message", "role": "user", "text": "from a bot", "origin": {"kind": "credential", "id": "crd_1", "name": "bot"}}), &mut out);
        records("ses_1", at, &json!({"id": "itm_8", "kind": "message", "role": "user", "text": "look here", "origin": {"kind": "session", "id": "ses_2"}}), &mut out);
        records("ses_1", at, &json!({"id": "itm_9", "kind": "message", "role": "user", "text": "Found it.", "origin": {"kind": "report", "session": "ses_2", "turn": "trn_2"}}), &mut out);
        let got: Vec<_> = out.iter().map(|r| (r.message.uid.as_str(), r.message.kind, r.message.text.as_str())).collect();
        assert_eq!(
            got,
            [
                ("itm_1:0", "user", "hello"),
                ("itm_2:0", "talk", "hi"),
                ("itm_4:0", "tool", r#"memory_use {"name":"tutor"}"#),
                ("itm_4:1", "result", "ok"),
                ("itm_7:0", "user", "from a bot"),
                ("itm_8:0", "from", "From the session ses_2:\n\nlook here"),
                ("itm_9:0", "report", "The session ses_2 reported the end of its turn trn_2."),
            ]
        );
        assert_eq!(out[2].route.as_deref(), Some("tutor"));
    }

    #[test]
    fn reads_session_records_and_items_and_nothing_else() {
        let created = json!({"cursor": "000000000001", "at": "2026-11-18T12:00:00.000Z", "session": "ses_1", "type": "session.created",
            "record": {"id": "ses_1", "cwd": "/w", "handle": null, "ephemeral": true}});
        let Some(Event::Session(id, s)) = meaning(&created) else { panic!() };
        assert_eq!(
            (id.as_str(), s),
            (
                "ses_1",
                Session {
                    handle: None,
                    ephemeral: true,
                    cwd: "/w".into(),
                    memory: None
                }
            )
        );
        let done = json!({"cursor": "2", "at": "2026-11-18T12:00:03.120Z", "session": "ses_1", "turn": "trn_1", "type": "item.completed", "item": {"id": "itm_1"}});
        let Some(Event::Item { date, .. }) = meaning(&done) else { panic!() };
        assert_eq!(date, "2026-11-18T12:00:03");
        assert!(meaning(&json!({"cursor": "3", "at": "t", "type": "turn.completed"})).is_none());
        assert!(matches!(meaning(&json!({"cursor": "4", "at": "t", "type": "gap"})), Some(Event::Gap(_))));
    }

    #[test]
    fn reads_session_memory_label() {
        let parse = |record: Value| session(&record).unwrap().memory;
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": "tutor"}})).as_deref(), Some("tutor"));
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": "  Jobs-2 "}})).as_deref(), Some("jobs-2"));
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": "bad_name"}})), None);
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": "../etc"}})), None);
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": "   "}})), None);
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {"memory": 123}})), None);
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w", "labels": {}})), None);
        assert_eq!(parse(json!({"id": "ses_1", "cwd": "/w"})), None);

        let updated = json!({
            "cursor": "5",
            "at": "2026-11-18T12:00:05.000Z",
            "session": "ses_1",
            "type": "session.updated",
            "record": {"id": "ses_1", "cwd": "/w", "handle": "h1", "ephemeral": false, "labels": {"memory": "Tutor"}}
        });
        let Some(Event::Session(id, s)) = meaning(&updated) else { panic!() };
        assert_eq!(id, "ses_1");
        assert_eq!(s.memory.as_deref(), Some("tutor"));
    }

    #[test]
    fn caps_http_body_and_chunk_sizes() {
        let mut ok_chunked = std::io::Cursor::new(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".as_slice());
        assert_eq!(read_http_body(&mut ok_chunked, true, 64).unwrap(), b"hello world");

        // Malformed huge hex chunk size is rejected before allocating.
        let mut huge_chunk = std::io::Cursor::new(b"ffffffffffffffff\r\n".as_slice());
        assert!(read_http_body(&mut huge_chunk, true, 64).is_err());

        // Cumulative chunk total above max_body is rejected.
        let mut over_chunked = std::io::Cursor::new(b"5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n".as_slice());
        assert!(read_http_body(&mut over_chunked, true, 8).is_err());

        // Unchunked payload above max_body is rejected without reading unboundedly.
        let mut over_plain = std::io::Cursor::new(vec![b'x'; 20]);
        assert!(read_http_body(&mut over_plain, false, 16).is_err());

        let mut ok_plain = std::io::Cursor::new(vec![b'x'; 16]);
        assert_eq!(read_http_body(&mut ok_plain, false, 16).unwrap().len(), 16);
    }
}
