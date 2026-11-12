//! `hippo2 backfill DIR`: one-time import of the harness history that only the
//! old hippo store (Libri's memory service) still holds. Claude Code deletes
//! its session logs after 30 days, and Muse's early logs are gone, so for
//! those sessions the old store's copy is the only one.
//!
//! What is imported: records in DIR/main/*.jsonl that the old hippo read from
//! a harness log (src.h claude, codex, opencode, muse), for sessions hippo2
//! does not already hold from the live logs. A live log wins whole: its text
//! is verbatim, where the old store trimmed some tool output. Each imported
//! row's uid is "hippo:<old id>", so a second run adds nothing; a row equal
//! to a stored one (same session, second, kind and text) is skipped as well.
//! Sessions listed in DIR/offrecord.jsonl (the off-record marker Libri used
//! until 2026-10-09) are never imported.

use crate::ingest::{Ingest, Record};
use crate::store::Message;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;

#[derive(Default, Debug)]
pub struct Report {
    pub read: u64,
    pub added: u64,
    pub live_sessions: u64,
    pub duplicates: u64,
    pub off_record: u64,
}

/// An old-store record as a message, if it came from a harness log.
pub fn message(x: &Value) -> Option<Message> {
    let harness = match x["src"]["h"].as_str()? {
        "claude" => "claude-code",
        "codex" => "codex",
        "opencode" => "opencode",
        "muse" => "muse",
        _ => return None,
    };
    let kind = match x["kind"].as_str()? {
        "user" | "work" => "user",
        "talk" => "talk",
        "tool" => "tool",
        "echo" => "result",
        _ => return None,
    };
    Some(Message {
        uid: format!("hippo:{}", x["i"].as_i64()?),
        harness,
        session: x["src"]["s"].as_str()?.to_owned(),
        kind,
        date: crate::time::parse(x["date"].as_str()?)?,
        text: x["text"].as_str()?.to_owned(),
    })
}

/// (harness, session) pairs taken off the record.
fn off_record(dir: &Path) -> HashSet<(String, String)> {
    let Ok(text) = std::fs::read_to_string(dir.join("offrecord.jsonl")) else { return HashSet::new() };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|x| {
            let h = match x["harness"].as_str()? {
                "claude" => "claude-code",
                h => h,
            };
            Some((h.to_owned(), x["session"].as_str()?.to_owned()))
        })
        .collect()
}

pub fn run(ing: &mut Ingest, dir: &Path) -> Result<Report, String> {
    let off = off_record(dir);
    let mut days: Vec<_> = std::fs::read_dir(dir.join("main")).map_err(|e| format!("{}: {e}", dir.display()))?.flatten().map(|e| e.path()).collect();
    days.retain(|p| p.extension().is_some_and(|e| e == "jsonl"));
    days.sort();
    // Whether hippo2 holds a session from its live log, asked once per session.
    let mut live: HashMap<(String, String), bool> = HashMap::new();
    let mut rep = Report::default();
    for day in days {
        let file = std::fs::File::open(&day).map_err(|e| e.to_string())?;
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { continue };
            let Ok(x) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(m) = message(&x) else { continue };
            rep.read += 1;
            let key = (m.harness.to_owned(), m.session.clone());
            if off.contains(&key) {
                rep.off_record += 1;
                continue;
            }
            // A session lives in the memory it is routed to (memory_use or its folder), main if none.
            let memory = ing.memory_of(&m.session);
            let held = match live.get(&key) {
                Some(&h) => h,
                None => {
                    let h = ing.writer(&memory).and_then(|w| w.has_live_session(m.harness, &m.session)).map_err(|e| e.to_string())?;
                    live.insert(key, h);
                    if h {
                        rep.live_sessions += 1;
                    }
                    h
                }
            };
            if held {
                continue;
            }
            if ing.writer(&memory).and_then(|w| w.holds(&m)).map_err(|e| e.to_string())? {
                rep.duplicates += 1;
                continue;
            }
            if ing.file(Record::new(m)).map_err(|e| e.to_string())? {
                rep.added += 1;
            }
        }
        ing.finish().map_err(|e| e.to_string())?;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_imported_records_and_skips_libri_own() {
        let claude = r#"{"i":62,"kind":"user","chat":"launch-ship","text":"launch the ship","size":35,"date":"2026-07-14T08:59:14-04:00","src":{"h":"claude","s":"5fc9db90-d679-42e2-aca5-2439df1bb277","e":"19c5fb76"}}"#;
        let m = message(&serde_json::from_str(claude).unwrap()).unwrap();
        assert_eq!((m.uid.as_str(), m.harness, m.kind, m.date.as_str()), ("hippo:62", "claude-code", "user", "2026-07-14T12:59:14"));
        let echo = r#"{"i":17954,"kind":"echo","text":"{}","date":"2026-10-12T18:40:35-04:00","src":{"h":"muse","s":"01a13246"}}"#;
        assert_eq!(message(&serde_json::from_str(echo).unwrap()).unwrap().kind, "result");
        let own = r#"{"i":100332,"kind":"talk","text":"Sent Kira.","date":"2026-11-11T22:50:50-05:00","src":{"h":"yeoman","s":"Bridge"}}"#;
        assert!(message(&serde_json::from_str(own).unwrap()).is_none());
        assert!(message(&serde_json::from_str(r#"{"i":1,"kind":"talk","text":"x","date":"2026-11-11T22:50:50-05:00"}"#).unwrap()).is_none());
    }
}
