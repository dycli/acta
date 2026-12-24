//! OpenCode keeps sessions in SQLite under ~/.local/share/opencode, read here
//! read-only. Two schemas are on disk:
//!
//! - opencode.db (current): `session_message` rows of type user (the typed
//!   text in data.text) and assistant (data.content blocks: text, tool with
//!   state.input and state.content, reasoning). Rows of type system,
//!   synthetic, compaction, idle and model-switched are injected or
//!   bookkeeping and are dropped.
//! - opencode-stable.db (the earlier release): `message` rows with their
//!   `part` rows (text, tool with state.input and state.output, reasoning,
//!   step markers, files). Synthetic text parts and compaction summaries are
//!   dropped.
//!
//! Subagent sessions (parent_id set) are left out. An assistant message is
//! read once it has completed; the cursor is the last update time read, held
//! a few seconds behind the clock so rows still being written are read later.
//! Libri deletes each OpenCode session it runs when the turn ends, so these
//! are sessions run directly (Paseo, the TUI, opencode web).

use crate::ingest::{Record, Table, home_dir, text_of, tool_record};
use crate::store::Message;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

pub struct OpenCode {
    pub root: PathBuf,
}

/// Rows younger than this are left for the next pass.
const SETTLE_MS: i64 = 5000;

type FileSig = (u64, Option<SystemTime>);
type SeenEntry = (i64, FileSig, Option<FileSig>);
static SEEN: LazyLock<Mutex<HashMap<PathBuf, SeenEntry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn file_sig(path: &Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn is_settled(sig: &FileSig, wal: &Option<FileSig>) -> bool {
    let newest = [sig.1, wal.and_then(|w| w.1)].into_iter().flatten().max();
    let Some(t) = newest else { return false };
    let Ok(age) = SystemTime::now().duration_since(t) else { return false };
    age >= Duration::from_millis((SETTLE_MS + 2000) as u64)
}

impl OpenCode {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_OPENCODE_DATA", ".local/share/opencode")
    }
}

fn message(id: &str, n: usize, session: &str, kind: &'static str, created: i64, text: String) -> Option<Message> {
    Some(Message { uid: format!("{id}:{n}"), harness: "opencode", session: session.to_owned(), kind, date: crate::time::from_millis(created)?, text })
}

/// A tool block as a call and its output.
fn tool(id: &str, n: usize, session: &str, created: i64, name: &str, state: &Value, output: String) -> Vec<Record> {
    let call = message(id, 2 * n, session, "tool", created, format!("{name} {}", state["input"])).map(|m| tool_record(m, name, &state["input"]));
    let result = message(id, 2 * n + 1, session, "result", created, output).map(Record::new);
    call.into_iter().chain(result).collect()
}

/// Read-only. A WAL database whose owner has closed it has no -shm file,
/// and the service may not create one (its home is mounted read-only), so
/// with no -wal present it is opened as immutable: nothing is writing it.
fn open(db: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
    let uri = |q: &str| format!("file:{}?{q}", db.display());
    let c = Connection::open_with_flags(uri("mode=ro"), flags)?;
    match c.query_row("select count(*) from sqlite_master", [], |_| Ok(())) {
        Err(_) if !Path::new(&format!("{}-wal", db.display())).exists() => Connection::open_with_flags(uri("immutable=1"), flags),
        Err(e) => Err(e),
        Ok(()) => Ok(c),
    }
}

fn has_table(c: &Connection, name: &str) -> rusqlite::Result<bool> {
    c.query_row("select count(*) from sqlite_master where type='table' and name=?", [name], |r| r.get::<_, i64>(0)).map(|n| n > 0)
}

impl Table for OpenCode {
    fn databases(&self) -> Vec<PathBuf> {
        ["opencode.db", "opencode-stable.db"].iter().map(|n| self.root.join(n)).filter(|p| p.exists()).collect()
    }

    fn read(&self, db: &Path, cursor: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64> {
        let sig = file_sig(db);
        let wal = file_sig(&PathBuf::from(format!("{}-wal", db.display())));
        if let Some(s) = sig
            && is_settled(&s, &wal)
            && SEEN.lock().ok().is_some_and(|m| m.get(db) == Some(&(cursor, s, wal)))
        {
            return Ok(cursor);
        }
        let c = open(db)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        let settled = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64) - SETTLE_MS;
        // The earlier release also has a session_message table; session_v2 marks the current one.
        let next = if has_table(&c, "session_v2")? {
            read_current(&c, cursor, settled, out)?
        } else if has_table(&c, "message")? {
            read_stable(&c, cursor, settled, out)?
        } else {
            cursor
        };
        if let Some(s) = sig
            && is_settled(&s, &wal)
            && let Ok(mut m) = SEEN.lock()
        {
            m.insert(db.to_path_buf(), (next, s, wal));
        }
        Ok(next)
    }
}

fn read_current(c: &Connection, cursor: i64, settled: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64> {
    let mut st = c.prepare(
        "select m.id, m.session_id, m.type, m.time_created, m.time_updated, m.data, s.directory from session_message m join session_v2 s on s.id=m.session_id
         where s.parent_id is null and m.time_updated>? and m.time_updated<=? order by m.time_updated",
    )?;
    let mut next = cursor;
    let mut q = st.query(params![cursor, settled])?;
    while let Some(r) = q.next()? {
        let (id, session, kind, created, updated, data): (String, String, String, i64, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
        next = next.max(updated);
        let Ok(x) = serde_json::from_str::<Value>(&data) else { continue };
        let start = out.len();
        let directory: Option<String> = r.get(6)?;
        match kind.as_str() {
            "user" => out.extend(message(&id, 0, &session, "user", created, x["text"].as_str().unwrap_or("").to_owned()).map(Record::new)),
            "assistant" if x["time"]["completed"].is_number() => {
                for (n, b) in x["content"].as_array().into_iter().flatten().enumerate() {
                    match b["type"].as_str() {
                        Some("text") => out.extend(message(&id, 2 * n, &session, "talk", created, b["text"].as_str().unwrap_or("").to_owned()).map(Record::new)),
                        Some("tool") => out.extend(tool(&id, n, &session, created, b["name"].as_str().unwrap_or(""), &b["state"], text_of(&b["state"]["content"], "text"))),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        out[start..].iter_mut().for_each(|r| r.directory.clone_from(&directory));
    }
    Ok(next)
}

fn read_stable(c: &Connection, cursor: i64, settled: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64> {
    let mut st = c.prepare(
        "select m.id, m.session_id, m.time_created, m.time_updated, m.data, s.directory from message m join session s on s.id=m.session_id
         where s.parent_id is null and m.time_updated>? and m.time_updated<=? order by m.time_updated",
    )?;
    let mut parts = c.prepare("select data from part where message_id=? order by id")?;
    let mut next = cursor;
    let mut q = st.query(params![cursor, settled])?;
    while let Some(r) = q.next()? {
        let (id, session, created, updated, data): (String, String, i64, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let directory: Option<String> = r.get(5)?;
        let start = out.len();
        next = next.max(updated);
        let Ok(x) = serde_json::from_str::<Value>(&data) else { continue };
        let role = x["role"].as_str().unwrap_or("");
        if role == "assistant" && (x["summary"] == true || !x["time"]["completed"].is_number()) {
            continue;
        }
        let ps: Vec<Value> = parts.query_map([&id], |r| r.get::<_, String>(0))?.filter_map(|d| serde_json::from_str(&d.ok()?).ok()).collect();
        for (n, p) in ps.iter().enumerate() {
            match (role, p["type"].as_str()) {
                (_, Some("text")) if p["synthetic"] == true => {}
                ("user", Some("text")) => out.extend(message(&id, 2 * n, &session, "user", created, p["text"].as_str().unwrap_or("").to_owned()).map(Record::new)),
                ("assistant", Some("text")) => out.extend(message(&id, 2 * n, &session, "talk", created, p["text"].as_str().unwrap_or("").to_owned()).map(Record::new)),
                ("assistant", Some("tool")) => out.extend(tool(&id, n, &session, created, p["tool"].as_str().unwrap_or(""), &p["state"], p["state"]["output"].as_str().unwrap_or("").to_owned())),
                _ => {}
            }
        }
        out[start..].iter_mut().for_each(|r| r.directory.clone_from(&directory));
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hippo2-test-opencode-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn kinds(out: &[Record]) -> Vec<(&str, &str)> {
        out.iter().map(|r| (r.message.kind, r.message.text.as_str())).collect()
    }

    // Rows below follow Water's opencode.db and opencode-stable.db (Oct 2026), texts shortened.
    #[test]
    fn reads_the_current_schema() {
        let d = scratch("current");
        let c = Connection::open(d.join("opencode.db")).unwrap();
        c.execute_batch(
            r#"create table session_v2(id text primary key, parent_id text, directory text);
            create table session_message(id text primary key, session_id text, type text, seq integer, time_created integer, time_updated integer, data text);
            insert into session_v2 values('ses_a', null, '/home/max/ark/monix'), ('ses_sub', 'ses_a', '/home/max/ark/monix');
            insert into session_message values
              ('msg_1','ses_a','user',1,1792800465995,1792800465995,'{"time":{"created":1792800465995},"text":"what is on fire","files":[]}'),
              ('msg_2','ses_a','system',2,1792800466000,1792800466000,'{"text":"The Code Mode tool catalog has changed."}'),
              ('msg_3','ses_a','assistant',3,1792800467000,1792800469000,'{"time":{"created":1792800467000,"completed":1792800469000},"content":[{"type":"reasoning","text":"thinking"},{"type":"tool","name":"shell","state":{"status":"completed","input":{"command":"uptime"},"content":[{"type":"text","text":"up 3 days\n"}]}},{"type":"text","text":"Fire is up."}]}'),
              ('msg_4','ses_a','assistant',4,1792800470000,1792800471000,'{"time":{"created":1792800470000},"content":[{"type":"text","text":"still streaming"}]}'),
              ('msg_5','ses_sub','user',1,1792800472000,1792800472000,'{"text":"subagent prompt"}');"#,
        )
        .unwrap();
        let mut out = vec![];
        let next = OpenCode { root: d.clone() }.read(&d.join("opencode.db"), 0, &mut out).unwrap();
        assert_eq!(kinds(&out), [("user", "what is on fire"), ("tool", r#"shell {"command":"uptime"}"#), ("result", "up 3 days\n"), ("talk", "Fire is up.")]);
        assert_eq!((out[0].message.date.as_str(), out[0].message.session.as_str()), ("2026-10-24T00:07:45", "ses_a"));
        assert!(out.iter().all(|r| r.directory.as_deref() == Some("/home/max/ark/monix")));
        assert_eq!(next, 1792800471000);
        // The streaming reply is read once it completes, past the cursor.
        c.execute(r#"update session_message set time_updated=1792800480000, data='{"time":{"created":1792800470000,"completed":1792800480000},"content":[{"type":"text","text":"done now"}]}' where id='msg_4'"#, []).unwrap();
        let mut out = vec![];
        OpenCode { root: d.clone() }.read(&d.join("opencode.db"), next, &mut out).unwrap();
        assert_eq!(kinds(&out), [("talk", "done now")]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reads_the_stable_schema() {
        let d = scratch("stable");
        let c = Connection::open(d.join("opencode-stable.db")).unwrap();
        c.execute_batch(
            r##"create table session(id text primary key, parent_id text, directory text);
            create table message(id text primary key, session_id text, time_created integer, time_updated integer, data text);
            create table part(id text primary key, message_id text, session_id text, time_created integer, time_updated integer, data text);
            insert into session values('ses_a', null, '/home/max');
            insert into message values
              ('msg_1','ses_a',1784238185968,1784238185968,'{"role":"user","time":{"created":1784238185968}}'),
              ('msg_2','ses_a',1784238190000,1784238199000,'{"role":"assistant","time":{"created":1784238190000,"completed":1784238199000}}'),
              ('msg_3','ses_a',1784238200000,1784238201000,'{"role":"assistant","summary":true,"time":{"created":1784238200000,"completed":1784238201000}}');
            insert into part values
              ('prt_1','msg_1','ses_a',0,0,'{"type":"text","text":"Launch the ship "}'),
              ('prt_2','msg_1','ses_a',0,0,'{"type":"text","synthetic":true,"text":"Called the Read tool with the following input"}'),
              ('prt_3','msg_2','ses_a',0,0,'{"type":"step-start"}'),
              ('prt_4','msg_2','ses_a',0,0,'{"type":"tool","tool":"read","callID":"c1","state":{"status":"completed","input":{"filePath":"HANDOFF.md"},"output":"# Shift handoff"}}'),
              ('prt_5','msg_2','ses_a',0,0,'{"type":"text","text":"Launched."}'),
              ('prt_6','msg_3','ses_a',0,0,'{"type":"text","text":"Summary of the conversation so far"}');"##,
        )
        .unwrap();
        let mut out = vec![];
        OpenCode { root: d.clone() }.read(&d.join("opencode-stable.db"), 0, &mut out).unwrap();
        assert_eq!(kinds(&out), [("user", "Launch the ship "), ("tool", r#"read {"filePath":"HANDOFF.md"}"#), ("result", "# Shift handoff"), ("talk", "Launched.")]);
        assert!(out.iter().all(|r| r.directory.as_deref() == Some("/home/max")));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
