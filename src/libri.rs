//! Libri's own chats and worker sessions, read from the stores of Libri's
//! memory service (the old hippo), read-only. This reader is meant to be
//! deleted with Libri's current design: nothing outside this file and the
//! source list in main.rs knows Libri's formats.
//!
//! Where: /etc/libri/libri.toml (HIPPO2_LIBRI_CONFIG) names Libri's `state`
//! folder and, under [hippo], the main store's `dir` (default state/hippo).
//! Each named Libri memory keeps its own store at state/memories/<id>/hippo.
//! A store holds the chat as day files, main/YYYY-MM-DD.jsonl, and each
//! worker's own turns as workers/<worker>/main/YYYY-MM-DD.jsonl, one record
//! per line: {i, kind, chat?, text, date, src?}.
//!
//! What is kept: records Libri itself wrote (no `src`, or src.h "yeoman",
//! Libri's earlier name). Records the old hippo imported from harness logs
//! (src.h claude, codex, opencode, muse) are skipped: hippo2 reads those
//! logs itself. The injected context (hippo view, system prompt, worker
//! lists) is never written to these stores, so there is nothing to strip.
//!
//! Routing: the main store files to `main`; a named Libri memory's store
//! files to the hippo2 memory of the same id, as a pre-assigned session.

use crate::ingest::{DEFAULT_MEMORY, Format, Record};
use crate::store::{Message, valid_name};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct Libri {
    /// Each store's folder and the memory it files to.
    stores: Vec<(PathBuf, String)>,
}

impl Libri {
    /// The stores named by Libri's configuration, or None when this host has no Libri.
    pub fn discover() -> Option<Libri> {
        let config = std::env::var_os("HIPPO2_LIBRI_CONFIG").map(PathBuf::from).unwrap_or_else(|| "/etc/libri/libri.toml".into());
        let text = std::fs::read_to_string(config).ok()?;
        let state = PathBuf::from(setting(&text, "", "state")?);
        let main = setting(&text, "hippo", "dir").map(PathBuf::from).unwrap_or_else(|| state.join("hippo"));
        let mut stores = vec![(main, DEFAULT_MEMORY.to_owned())];
        for m in std::fs::read_dir(state.join("memories")).into_iter().flatten().flatten() {
            let id = m.file_name().to_string_lossy().to_lowercase();
            if valid_name(&id) && id != DEFAULT_MEMORY {
                stores.push((m.path().join("hippo"), id));
            }
        }
        Some(Libri { stores })
    }

    /// The store a day file belongs to, and the session it records:
    /// "<memory>/<chat>" for the store's chat, "<memory>/<worker>" for a worker.
    fn place(&self, path: &Path, x: &Value) -> Option<(&str, String)> {
        let (root, memory) = self.stores.iter().find(|(r, _)| path.starts_with(r))?;
        let rel: Vec<_> = path.strip_prefix(root).ok()?.iter().map(|c| c.to_string_lossy()).collect();
        let who = match rel.as_slice() {
            [m, _] if m == "main" => x["chat"].as_str().unwrap_or("chat").to_owned(),
            [w, name, m, _] if w == "workers" && m == "main" => name.to_string(),
            _ => return None,
        };
        Some((memory, format!("{memory}/{who}")))
    }
}

impl Format for Libri {
    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let days = |dir: PathBuf, out: &mut Vec<PathBuf>| {
            for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = f.path();
                if p.extension().is_some_and(|e| e == "jsonl") && p.file_name().is_some_and(|n| n.as_encoded_bytes()[0].is_ascii_digit()) {
                    out.push(p);
                }
            }
        };
        for (root, _) in &self.stores {
            days(root.join("main"), &mut out);
            for w in std::fs::read_dir(root.join("workers")).into_iter().flatten().flatten() {
                days(w.path().join("main"), &mut out);
            }
        }
        out
    }

    fn parse(&self, path: &Path, line: &[u8], out: &mut Vec<Record>) {
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        if x["src"]["h"].as_str().is_some_and(|h| h != "yeoman") {
            return;
        }
        let (Some(i), Some(text), Some(date)) = (x["i"].as_i64(), x["text"].as_str(), x["date"].as_str().and_then(utc)) else {
            return;
        };
        let kind = match x["kind"].as_str().unwrap_or("") {
            "user" | "work" | "from" => "user",
            "note" if text == "subagent" => return,
            "note" => "user", // a routine's prompt or Libri's own notice to the agent
            "talk" | "to" => "talk",
            "tool" => "tool",
            "echo" => "result",
            _ => return,
        };
        let Some((memory, session)) = self.place(path, &x) else { return };
        out.push(Record {
            message: Message { uid: i.to_string(), harness: "libri", session, kind, date, text: text.to_owned() },
            route: (memory != DEFAULT_MEMORY).then(|| memory.to_owned()),
        });
    }
}

/// A key's string value from the given section ("" for the top) of a TOML
/// file. Libri's two settings are plain `key = "value"` lines; a full TOML
/// parser would be a dependency for two lines.
fn setting(text: &str, section: &str, key: &str) -> Option<String> {
    let mut current = "";
    for line in text.lines().map(str::trim) {
        if let Some(s) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current = s;
        } else if current == section
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().trim_matches('"').to_owned());
        }
    }
    None
}

/// "2026-11-11T22:50:46-05:00" as UTC, "2026-11-12T03:50:46", the form the
/// Claude reader stores, so dates from both sort together.
fn utc(s: &str) -> Option<String> {
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let offset = match s.get(19..)? {
        "" | "Z" => 0,
        o => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (num(20, 22)? * 60 + num(23, 25)?)
        }
    };
    let minutes = days_from_civil(y, mo, d) * 1440 + h * 60 + mi - offset;
    let (days, m) = (minutes.div_euclid(1440), minutes.rem_euclid(1440));
    let (y, mo, d) = civil_from_days(days);
    Some(format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{se:02}", m / 60, m % 60))
}

// Howard Hinnant's civil-calendar conversions (days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader() -> Libri {
        Libri { stores: vec![("/s/hippo".into(), "main".into()), ("/v/memories/jobs/hippo".into(), "jobs".into())] }
    }

    fn parse(path: &str, line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        reader().parse(Path::new(path), line.as_bytes(), &mut out);
        out
    }

    // Lines below are copied from Water's store (2026-11-10/11), texts shortened.
    #[test]
    fn keeps_the_seat_chat_and_skips_imported_harness_logs() {
        let seat = r#"{"i":100332,"kind":"talk","chat":"bridge","text":"I've sent Kira back to build layer 4.","size":992,"date":"2026-11-11T22:50:50-05:00","src":{"h":"yeoman","s":"Bridge","e":"spool-1794455450133729993-738"}}"#;
        let r = parse("/s/hippo/main/2026-11-11.jsonl", seat);
        assert_eq!(r.len(), 1);
        let m = &r[0].message;
        assert_eq!((m.uid.as_str(), m.session.as_str(), m.kind, m.date.as_str()), ("100332", "main/bridge", "talk", "2026-11-12T03:50:50"));
        assert!(r[0].route.is_none());
        let imported = r#"{"i":5,"kind":"user","chat":"jump-back-miniman","text":"Jump back into miniman","size":22,"date":"2026-10-13T20:01:02-04:00","src":{"h":"claude","s":"97a3007f-cdd4-406d-8f2e-e4edba75ca6d"}}"#;
        assert!(parse("/s/hippo/main/2026-10-13.jsonl", imported).is_empty());
    }

    #[test]
    fn files_a_worker_under_its_own_session_and_maps_kinds() {
        let to = r#"{"i":98699,"kind":"to","text":"main: Ford, monix majors.","size":25,"date":"2026-11-11T09:02:00-05:00"}"#;
        let r = parse("/s/hippo/workers/ford-2026-11-11-0841/main/2026-11-11.jsonl", to);
        assert_eq!((r[0].message.session.as_str(), r[0].message.kind), ("main/ford-2026-11-11-0841", "talk"));
        let echo = r#"{"i":7,"kind":"echo","text":"ok","size":2,"date":"2026-11-11T09:02:00-05:00"}"#;
        assert_eq!(parse("/s/hippo/workers/w/main/2026-11-11.jsonl", echo)[0].message.kind, "result");
        let fork = r#"{"i":86871,"kind":"note","text":"subagent","size":14,"date":"2026-11-04T21:07:57-05:00"}"#;
        assert!(parse("/s/hippo/workers/w/main/2026-11-04.jsonl", fork).is_empty());
    }

    #[test]
    fn routes_a_named_memory_to_its_own_store() {
        let line = r#"{"i":1,"kind":"user","chat":"jobs","text":"find roles in Boston","size":20,"date":"2026-11-11T09:00:00-05:00"}"#;
        let r = parse("/v/memories/jobs/hippo/main/2026-11-11.jsonl", line);
        assert_eq!((r[0].message.session.as_str(), r[0].route.as_deref()), ("jobs/jobs", Some("jobs")));
    }

    #[test]
    fn converts_dates_to_utc() {
        assert_eq!(utc("2026-12-31T21:30:00-05:00").as_deref(), Some("2027-01-01T02:30:00"));
        assert_eq!(utc("2026-03-01T01:00:00+02:00").as_deref(), Some("2026-02-28T23:00:00"));
        assert_eq!(utc("2026-11-11T22:50:46").as_deref(), Some("2026-11-11T22:50:46"));
    }

    #[test]
    fn reads_libri_settings() {
        let t = "name = \"Bridge\"\nstate = \"/var/lib/libri\"\n\n[hippo]\ndir = \"/srv/storage/hippo\"\nshared = \"Bridge\"\n";
        assert_eq!(setting(t, "", "state").as_deref(), Some("/var/lib/libri"));
        assert_eq!(setting(t, "hippo", "dir").as_deref(), Some("/srv/storage/hippo"));
        assert_eq!(setting(t, "browser", "dir"), None);
    }
}
