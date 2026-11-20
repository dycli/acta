//! Libri's own record, read-only. This reader is meant to be deleted with
//! Libri's current design: nothing outside this file, the source list in
//! main.rs and the filter in ingest.rs knows Libri's formats.
//!
//! Where: /etc/libri/libri.toml (HIPPO2_LIBRI_CONFIG) names Libri's `state`
//! folder and, under [hippo], the main store's `dir` (default state/hippo).
//!
//! The chats: Libri's memory service (the old hippo) keeps each chat as day
//! files, <store>/main/YYYY-MM-DD.jsonl, one record per line
//! {i, kind, chat?, text, date, src?}: the main chat's store at `dir`, a named
//! memory's at state/memories/<id>/hippo. Kept: records Libri itself wrote (no
//! `src`, or src.h "yeoman", Libri's earlier name); records the old hippo
//! imported from harness logs are skipped, as hippo2 reads those logs itself.
//!
//! The workers: each keeps its log at state/task/<id>/log.jsonl, or
//! state/memories/<memory>/task/<id>/log.jsonl for a named memory's, one
//! record per line {kind, text, id?, date}. Only lines with a date are read:
//! older lines have none, and the old hippo's worker stores
//! (<store>/workers/<id>/main/*.jsonl, still read for that history) hold
//! them. A record's id is its byte offset in the log. A named memory's own
//! chat (task/memory-<id>) is in its hippo store, and harnesses' own agents
//! (task/.inner) are left out as other harnesses' subagents are.
//!
//! Libri's harness sessions: state/sessions/<chat>.json maps each harness to
//! the session Libri keeps for that chat or worker ({"claude": id, ...,
//! "last": harness}). Those sessions' messages are Libri's turns, recorded
//! above, so ingest drops them from the harness logs (`Sessions`).
//!
//! Routing: the main chat and main workers file to `main`; a named memory's
//! chat and workers file to the hippo2 memory of the same id.

use crate::ingest::{DEFAULT_MEMORY, Format, Record};
use crate::store::{Message, valid_name};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct Libri {
    /// Each hippo store's folder and the memory it files to.
    stores: Vec<(PathBuf, String)>,
    /// Each folder of worker logs and the memory it files to.
    tasks: Vec<(PathBuf, String)>,
}

/// Libri's settings file.
fn config() -> Option<String> {
    let path = std::env::var_os("HIPPO2_LIBRI_CONFIG").map(PathBuf::from).unwrap_or_else(|| "/etc/libri/libri.toml".into());
    std::fs::read_to_string(path).ok()
}

/// Libri's state folder, or None when this host has no Libri.
pub fn state() -> Option<PathBuf> {
    setting(&config()?, "", "state").map(PathBuf::from)
}

impl Libri {
    /// The stores named by Libri's configuration, or None when this host has no Libri.
    pub fn discover() -> Option<Libri> {
        let text = config()?;
        let state = PathBuf::from(setting(&text, "", "state")?);
        let main = setting(&text, "hippo", "dir").map(PathBuf::from).unwrap_or_else(|| state.join("hippo"));
        let mut stores = vec![(main, DEFAULT_MEMORY.to_owned())];
        let mut tasks = vec![(state.join("task"), DEFAULT_MEMORY.to_owned())];
        for m in std::fs::read_dir(state.join("memories")).into_iter().flatten().flatten() {
            let id = m.file_name().to_string_lossy().to_lowercase();
            if valid_name(&id) && id != DEFAULT_MEMORY {
                stores.push((m.path().join("hippo"), id.clone()));
                tasks.push((m.path().join("task"), id));
            }
        }
        Some(Libri { stores, tasks })
    }

    /// The memory a file belongs to, and the session it records:
    /// "<memory>/<chat>" for a store's chat, "<memory>/<worker>" for a worker.
    fn place(&self, path: &Path, x: &Value) -> Option<(&str, String)> {
        if let Some((root, memory)) = self.tasks.iter().find(|(r, _)| path.starts_with(r)) {
            let rel: Vec<_> = path.strip_prefix(root).ok()?.iter().map(|c| c.to_string_lossy()).collect();
            return match rel.as_slice() {
                [worker, log] if log == "log.jsonl" => Some((memory, format!("{memory}/{worker}"))),
                _ => None,
            };
        }
        let (root, memory) = self.stores.iter().find(|(r, _)| path.starts_with(r))?;
        let rel: Vec<_> = path.strip_prefix(root).ok()?.iter().map(|c| c.to_string_lossy()).collect();
        let who = match rel.as_slice() {
            [m, _] if m == "main" => x["chat"].as_str().unwrap_or("chat").to_owned(),
            [w, name, m, _] if w == "workers" && m == "main" => name.to_string(),
            _ => return None,
        };
        Some((memory, format!("{memory}/{who}")))
    }

    fn is_task_log(&self, path: &Path) -> bool {
        self.tasks.iter().any(|(r, _)| path.starts_with(r))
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
        for (root, _) in &self.tasks {
            for w in std::fs::read_dir(root).into_iter().flatten().flatten() {
                let name = w.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with('.') && !name.starts_with("memory-") {
                    let log = w.path().join("log.jsonl");
                    if log.is_file() {
                        out.push(log);
                    }
                }
            }
        }
        out
    }

    fn parse(&self, path: &Path, _session: &str, at: u64, line: &[u8], out: &mut Vec<Record>) {
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        if x["src"]["h"].as_str().is_some_and(|h| h != "yeoman") {
            return;
        }
        let task = self.is_task_log(path);
        let uid = if task { Some(format!("t{at}")) } else { x["i"].as_i64().map(|i| i.to_string()) };
        let (Some(uid), Some(text), Some(date)) = (uid, x["text"].as_str(), x["date"].as_str().and_then(crate::time::parse)) else {
            return;
        };
        let kind = match x["kind"].as_str().unwrap_or("") {
            "user" => "user",
            // Another agent's words: a worker's to the chat that started it
            // (`work`), or main's or another worker's to a worker (`from`),
            // filed apart from the person's as the core's log files them.
            "work" | "from" => "from",
            "note" if text == "subagent" => return,
            "note" => "user", // a routine's prompt or Libri's own notice to the agent
            "talk" | "to" => "talk",
            "tool" => "tool",
            "echo" => "result",
            _ => return,
        };
        let Some((memory, session)) = self.place(path, &x) else { return };
        let mut r = Record::new(Message { uid, harness: "libri", session, kind, date, text: text.to_owned() });
        r.route = (memory != DEFAULT_MEMORY).then(|| memory.to_owned());
        out.push(r);
    }
}

/// The harness sessions Libri keeps for its chats and workers, read from
/// state/sessions/*.json again whenever that folder changes (Libri replaces
/// a record by renaming a new file over it, which changes the folder).
pub struct Sessions {
    dir: PathBuf,
    seen: Option<SystemTime>,
    ids: HashSet<String>,
}

impl Sessions {
    pub fn new(state: &Path) -> Sessions {
        let mut s = Sessions { dir: state.join("sessions"), seen: None, ids: HashSet::new() };
        s.refresh();
        s
    }

    pub fn refresh(&mut self) {
        let now = std::fs::metadata(&self.dir).and_then(|m| m.modified()).ok();
        // A folder time is as coarse as the kernel's clock tick, so two records
        // written within one tick share it: read a folder changed lately again.
        let settled = now.and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() >= 2);
        if now == self.seen && settled {
            return;
        }
        self.seen = now;
        self.ids.clear();
        for f in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(Value::Object(map)) = std::fs::read(&p).map_err(|_| ()).and_then(|b| serde_json::from_slice(&b).map_err(|_| ())) else {
                continue;
            };
            // Every harness's id, `<harness>.next` (named before the CLI starts) too;
            // `last` and the `<harness>.made` notes name no session.
            for (k, v) in map {
                if k != "last" && !k.ends_with(".made")
                    && let Some(id) = v.as_str().filter(|id| !id.is_empty())
                {
                    self.ids.insert(id.to_owned());
                }
            }
        }
    }

    /// Whether a harness session is one Libri runs.
    pub fn holds(&self, session: &str) -> bool {
        self.ids.contains(session)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reader() -> Libri {
        Libri {
            stores: vec![("/s/hippo".into(), "main".into()), ("/v/memories/jobs/hippo".into(), "jobs".into())],
            tasks: vec![("/v/task".into(), "main".into()), ("/v/memories/jobs/task".into(), "jobs".into())],
        }
    }

    fn parse_at(path: &str, at: u64, line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        reader().parse(Path::new(path), "", at, line.as_bytes(), &mut out);
        out
    }

    #[test]
    fn reads_dated_worker_log_lines_under_the_old_worker_session() {
        let talk = r#"{"kind":"talk","text":"Pushed hippo2-memory.","date":"2026-11-12T17:30:00-05:00"}"#;
        let r = parse_at("/v/task/kira-2026-11-11-2236/log.jsonl", 4096, talk);
        let m = &r[0].message;
        assert_eq!((m.uid.as_str(), m.session.as_str(), m.kind, m.date.as_str()), ("t4096", "main/kira-2026-11-11-2236", "talk", "2026-11-12T22:30:00"));
        assert!(r[0].route.is_none());
        // Lines from before Libri dated them are in the old worker stores.
        let undated = r#"{"kind":"tool","text":"Bash {}","id":"toolu_01"}"#;
        assert!(parse_at("/v/task/kira-2026-11-11-2236/log.jsonl", 0, undated).is_empty());
        let jobs = r#"{"kind":"user","text":"find roles","date":"2026-11-12T17:30:00-05:00"}"#;
        let r = parse_at("/v/memories/jobs/task/finn-2026-11-12-0900/log.jsonl", 0, jobs);
        assert_eq!((r[0].message.session.as_str(), r[0].route.as_deref()), ("jobs/finn-2026-11-12-0900", Some("jobs")));
    }

    #[test]
    fn lists_worker_logs_but_not_memory_chats_or_inner_agents() {
        let dir = std::env::current_dir().unwrap().join("target/test-libri-files");
        let _ = std::fs::remove_dir_all(&dir);
        for w in ["task/ada-1", "task/.inner/x", "memories/tutor/task/memory-tutor", "memories/tutor/task/bo-2"] {
            std::fs::create_dir_all(dir.join(w)).unwrap();
            std::fs::write(dir.join(w).join("log.jsonl"), "").unwrap();
        }
        let l = Libri {
            stores: vec![],
            tasks: vec![(dir.join("task"), "main".into()), (dir.join("memories/tutor/task"), "tutor".into())],
        };
        let mut got: Vec<_> = l.files().iter().map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned()).collect();
        got.sort();
        assert_eq!(got, ["memories/tutor/task/bo-2/log.jsonl", "task/ada-1/log.jsonl"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn knows_the_sessions_libri_keeps() {
        let dir = std::env::current_dir().unwrap().join("target/test-libri-sessions");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::write(dir.join("sessions/main.json"), r#"{"claude":"c-1","claude.next":"n-1","codex":"x-1","opencode.made":"m","last":"claude"}"#).unwrap();
        let mut s = Sessions::new(&dir);
        // A session Libri names before the CLI starts (`claude.next`) is Libri's too.
        assert!(s.holds("c-1") && s.holds("n-1") && s.holds("x-1"));
        assert!(!s.holds("m") && !s.holds("claude") && !s.holds("c-2"));
        // Libri writes a record by renaming a new file over it.
        std::fs::write(dir.join("sessions/worker-ada.tmp"), r#"{"claude":"c-2","last":"claude"}"#).unwrap();
        std::fs::rename(dir.join("sessions/worker-ada.tmp"), dir.join("sessions/worker-ada.json")).unwrap();
        s.refresh();
        assert!(s.holds("c-2"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn parse(path: &str, line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        reader().parse(Path::new(path), "", 0, line.as_bytes(), &mut out);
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
        let work = r#"{"i":110204,"kind":"work","chat":"bridge","text":"[Ada] reply (ada-2026-11-18-1033)\nThe fix is pushed.","size":49,"date":"2026-11-20T13:23:00-05:00"}"#;
        let r = parse("/s/hippo/main/2026-11-20.jsonl", work);
        let m = &r[0].message;
        assert_eq!((m.uid.as_str(), m.session.as_str(), m.kind), ("110204", "main/bridge", "from"));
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
        let from = r#"{"date":"2026-11-13T14:21:03-05:00","kind":"from","text":"Bob (reply): The audit is written."}"#;
        let r = parse_at("/v/task/ada-2026-11-13-1000/log.jsonl", 512, from);
        let m = &r[0].message;
        assert_eq!((m.uid.as_str(), m.session.as_str(), m.kind, m.text.as_str()), ("t512", "main/ada-2026-11-13-1000", "from", "Bob (reply): The audit is written."));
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
    fn reads_libri_settings() {
        let t = "name = \"Bridge\"\nstate = \"/var/lib/libri\"\n\n[hippo]\ndir = \"/srv/storage/hippo\"\nshared = \"Bridge\"\n";
        assert_eq!(setting(t, "", "state").as_deref(), Some("/var/lib/libri"));
        assert_eq!(setting(t, "hippo", "dir").as_deref(), Some("/srv/storage/hippo"));
        assert_eq!(setting(t, "browser", "dir"), None);
    }
}
