//! Muse Code sessions: ~/.local/share/muse/sessions/YYYY/MM/DD/<session>/
//! session.jsonl, one event record per line (some lines are transaction
//! frames or markers for records kept elsewhere, and hold no conversation).
//! The conversation is in run events (payload_type "runtime.session", kind
//! "run"): `started` carries the user's prompt, `assistant_message_committed`
//! a reply, `assistant_tool_calls_committed` the tool calls and
//! `tool_result_batch_committed` their output. Dropped: reasoning, context
//! blocks and reminders Muse injects, model and task bookkeeping. Subagent
//! sessions (<session>/subagent/) are not read.

use crate::ingest::{Format, Record, files_at, head_field, home_dir, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Lines that can hold a kept record; most of a session log is bookkeeping
/// and model input traces not worth parsing.
static KEPT: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new(r#""kind":"(started|assistant_message_committed|assistant_tool_calls_committed|tool_result_batch_committed)""#).unwrap());

pub struct Muse {
    pub root: PathBuf,
}

impl Muse {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_MUSE_SESSIONS", ".local/share/muse/sessions")
    }
}

impl Format for Muse {
    fn files(&self) -> Vec<PathBuf> {
        files_at(&self.root, 4, &|p| p.file_name().is_some_and(|n| n == "session.jsonl"))
    }

    /// The session metadata record near the start names the workspace.
    fn directory(&self, path: &Path, _first: &[u8]) -> Option<String> {
        head_field(path, "workspace_root")
    }

    fn parse(&self, _path: &Path, _session: &str, _at: u64, line: &[u8], out: &mut Vec<Record>) {
        if !KEPT.is_match(line) {
            return;
        }
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        let p = &x["payload"];
        if x["payload_type"] != "runtime.session" || p["kind"] != "run" || x["stream"]["kind"] != "session" {
            return;
        }
        let (Some(id), Some(session), Some(date)) = (x["id"].as_str(), x["stream"]["id"].as_str(), x["recorded_at"].as_i64().and_then(crate::time::from_micros)) else {
            return;
        };
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{id}:{n}"),
            harness: "muse",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        let e = &p["event"];
        let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
        match e["kind"].as_str().unwrap_or("") {
            "started" => out.push(Record::new(message(0, "user", text(&e["prompt"])))),
            "assistant_message_committed" => out.push(Record::new(message(0, "talk", text(&e["text"])))),
            "assistant_tool_calls_committed" => {
                for (n, c) in e["tool_calls"].as_array().into_iter().flatten().enumerate() {
                    let name = c["name"].as_str().unwrap_or("");
                    out.push(tool_record(message(n, "tool", format!("{name} {}", c["args"].as_str().unwrap_or(""))), name, &c["args"]));
                }
            }
            "tool_result_batch_committed" => {
                for (n, r) in e["results"].as_array().into_iter().flatten().enumerate() {
                    out.push(Record::new(message(n, "result", text(&r["text"]))));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        Muse { root: "/m".into() }.parse(Path::new("/m/2026/11/11/s/session.jsonl"), "", 0, line.as_bytes(), &mut out);
        out
    }

    fn run(event: &str) -> String {
        format!(
            r#"{{"schema_version":1,"id":"01a1cd84-5b6c","stream":{{"kind":"session","id":"01a1cd84-5803"}},"sequence":20,"recorded_at":1794449365868568,"record_type":"event","payload_type":"runtime.session","payload_schema_version":1,"payload":{{"event":{event},"kind":"run","run_id":"r1"}}}}"#
        )
    }

    // Lines below follow Water's Muse 1.4.15 session logs (2026-11-11), texts shortened.
    #[test]
    fn keeps_prompt_replies_and_tools() {
        let r = parse(&run(r#"{"kind":"started","prompt":"You write test questions for an AI assistant's long-term memory."}"#));
        let m = &r[0].message;
        assert_eq!((m.kind, m.session.as_str(), m.date.as_str(), m.uid.as_str()), ("user", "01a1cd84-5803", "2026-11-12T02:09:25", "01a1cd84-5b6c:0"));
        assert_eq!(parse(&run(r#"{"kind":"assistant_message_committed","message_id":"66a7","text":"{\"questions\": []}"}"#))[0].message.kind, "talk");
        let calls = parse(&run(r#"{"kind":"assistant_tool_calls_committed","tool_calls":[{"args":"{\"command\":\"ls\"}","call_id":"c1","name":"bash"},{"args":"{\"name\":\"jobs\"}","call_id":"c2","name":"hippo2__memory_use"}]}"#));
        assert_eq!((calls[0].message.text.as_str(), calls[1].route.as_deref()), (r#"bash {"command":"ls"}"#, Some("jobs")));
        assert_eq!(parse(&run(r#"{"kind":"tool_result_batch_committed","results":[{"text":"a.txt"}]}"#))[0].message.kind, "result");
    }

    #[test]
    fn names_the_workspace_from_the_session_metadata() {
        let dir = std::env::temp_dir().join(format!("hippo2-test-muse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("session.jsonl");
        let meta = r#"{"schema_version":1,"id":"01a1cbf2-2763","stream":{"kind":"session","id":"01a1cbf2-2632"},"sequence":3,"payload_type":"runtime.session.metadata","payload":{"kind":"metadata","record":{"model_id":"muse-wonder-full-1.0","workspace_root":"/home/bridge/ark/hippo-climb/r2/cwd"}}}"#;
        std::fs::write(&f, format!("{{\"schema_version\":1}}\n{meta}\n")).unwrap();
        assert_eq!(Muse { root: dir.clone() }.directory(&f, b"").as_deref(), Some("/home/bridge/ark/hippo-climb/r2/cwd"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drops_reasoning_reminders_and_frames() {
        assert!(parse(&run(r#"{"kind":"reasoning_summary_committed","text":"Evaluating"}"#)).is_empty());
        assert!(parse(&run(r#"{"kind":"reminder_installed","advisory_text":"Exercise this the way the user will"}"#)).is_empty());
        assert!(parse(&run(r#"{"kind":"context_block_updated","text":"<system-reminder>Current session id</system-reminder>"}"#)).is_empty());
        assert!(parse(r#"{"retained_marker":"omitted_live_only","schema_version":1,"stream":{"kind":"session","id":"s"}}"#).is_empty());
    }
}
