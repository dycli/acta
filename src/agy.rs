//! Antigravity CLI (`agy`) sessions:
//! ~/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript_full.jsonl,
//! one JSON step per line. Kept: explicit user requests (stripped of
//! `<ADDITIONAL_METADATA>` boilerplate), planner replies, tool calls (including
//! lazy MCP calls wrapped in `call_mcp_tool`), and tool results (`GENERIC`).
//! Dropped: subagent sessions (whose step 0 is `SYSTEM_MESSAGE`), thinking, and
//! internal system steps. Sessions run through Libri core carry the same brain
//! UUID as their core handle and are skipped by `Ingest::file`.

use crate::ingest::{Format, Record, home_dir, tool_effect, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct Agy {
    pub root: PathBuf,
}

impl Agy {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_AGY_BRAIN", ".gemini/antigravity-cli/brain")
    }
}

impl Format for Agy {
    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let logs = entry.path().join(".system_generated/logs");
            let full = logs.join("transcript_full.jsonl");
            if full.is_file() {
                out.push(full);
            } else {
                let compact = logs.join("transcript.jsonl");
                if compact.is_file() {
                    out.push(compact);
                }
            }
        }
        out
    }

    /// Session id is the `<uuid>` brain directory name. Subagent brains begin
    /// with a `SYSTEM_MESSAGE` step and are left out.
    fn begin(&self, path: &Path, first: &[u8]) -> Option<String> {
        if let Ok(x) = serde_json::from_slice::<Value>(first)
            && (x["type"] == "SYSTEM_MESSAGE" || x["source"] == "SYSTEM")
        {
            return None;
        }
        // <root>/<session>/.system_generated/logs/transcript_full.jsonl
        let session = path.parent()?.parent()?.parent()?.file_name()?.to_str()?;
        Some(session.to_owned())
    }

    fn parse(&self, _path: &Path, session: &str, at: u64, line: &[u8], out: &mut Vec<Record>) {
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        let Some(date) = x["created_at"].as_str().and_then(crate::time::parse) else { return };
        let step = x["step_index"].as_u64().map_or_else(|| format!("at{at}"), |i| i.to_string());
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{step}:{n}"),
            harness: "agy",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        match x["type"].as_str().unwrap_or("") {
            "USER_INPUT" => {
                if x["source"].as_str() == Some("SYSTEM") {
                    return;
                }
                let raw = x["content"].as_str().unwrap_or("");
                let text = extract_user_request(raw);
                if !text.is_empty() {
                    out.push(Record::new(message(0, "user", text)));
                }
            }
            "PLANNER_RESPONSE" => {
                let mut n = 0;
                if let Some(text) = x["content"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Record::new(message(n, "talk", text.to_owned())));
                    n += 1;
                }
                for tc in x["tool_calls"].as_array().into_iter().flatten() {
                    let name = tc["name"].as_str().unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let args = &tc["args"];
                    if name == "call_mcp_tool" {
                        let server = unquote_str(&args["ServerName"]);
                        let tool = unquote_str(&args["ToolName"]);
                        let inner_args = &args["Arguments"];
                        let eff_name = if server.is_empty() { tool.clone() } else { format!("{server}.{tool}") };
                        let (route, moving) = tool_effect(&eff_name, inner_args);
                        let msg = message(n, "tool", format!("{eff_name} {inner_args}"));
                        out.push(Record { message: msg, route, moving, directory: None });
                    } else {
                        out.push(tool_record(message(n, "tool", format!("{name} {args}")), name, args));
                    }
                    n += 1;
                }
            }
            "GENERIC" => {
                if let Some(text) = x["content"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Record::new(message(0, "result", text.to_owned())));
                }
            }
            _ => {}
        }
    }
}

/// Strip Antigravity's `<USER_REQUEST>` wrapper and trailing metadata block,
/// keeping only what the user wrote.
fn extract_user_request(raw: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = raw.find(OPEN) {
        let rest = &raw[start + OPEN.len()..];
        if let Some(end) = rest.find(CLOSE) {
            return rest[..end].trim().to_owned();
        }
    }
    raw.trim().to_owned()
}

/// Compact `transcript.jsonl` sometimes double-encodes string args as JSON
/// strings (`"\"hippo2\""`); `transcript_full.jsonl` stores plain strings.
fn unquote_str(v: &Value) -> String {
    let Some(s) = v.as_str() else { return String::new() };
    serde_json::from_str::<String>(s).unwrap_or_else(|_| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        Agy { root: "/b".into() }.parse(
            Path::new("/b/11209917-7f47-4497-b098-c6dfa272e34c/.system_generated/logs/transcript_full.jsonl"),
            "11209917-7f47-4497-b098-c6dfa272e34c",
            0,
            line.as_bytes(),
            &mut out,
        );
        out
    }

    #[test]
    fn skips_subagent_brains_and_names_primary_sessions() {
        let agy = Agy { root: "/b".into() };
        let p = Path::new("/b/11209917-7f47-4497-b098-c6dfa272e34c/.system_generated/logs/transcript_full.jsonl");
        let user = br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-20T15:12:41Z","content":"<USER_REQUEST>\nhi\n</USER_REQUEST>"}"#;
        assert_eq!(agy.begin(p, user).as_deref(), Some("11209917-7f47-4497-b098-c6dfa272e34c"));
        let sub = br#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","created_at":"2026-12-20T13:25:17Z","content":"..."}"#;
        assert_eq!(agy.begin(p, sub), None);
    }

    #[test]
    fn parses_user_talk_lazy_mcp_memory_use_and_results() {
        let user = r#"{"step_index":9,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-20T15:13:28Z","content":"<USER_REQUEST>\nhearing me from here?\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-20T10:13:28-05:00.\n</ADDITIONAL_METADATA>"}"#;
        let r = parse(user);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].message.kind, r[0].message.text.as_str(), r[0].message.date.as_str()), ("user", "hearing me from here?", "2026-12-20T15:13:28"));

        let mcp = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T15:12:48Z","tool_calls":[{"name":"call_mcp_tool","args":{"Arguments":{"name":"tutor"},"ServerName":"hippo2","ToolName":"memory_use"}}]}"#;
        let r = parse(mcp);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].message.kind, "tool");
        assert_eq!(r[0].route.as_deref(), Some("tutor"));

        // Compact transcript.jsonl double-quoted string form also routes cleanly.
        let mcp_compact = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T15:12:48Z","tool_calls":[{"name":"call_mcp_tool","args":{"Arguments":"{\"name\":\"shop\"}","ServerName":"\"hippo2\"","ToolName":"\"memory_use\""}}]}"#;
        assert_eq!(parse(mcp_compact)[0].route.as_deref(), Some("shop"));

        let reply = r#"{"step_index":10,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T15:13:28Z","thinking":"hidden","content":"Loud and clear."}"#;
        let r = parse(reply);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].message.kind, r[0].message.text.as_str()), ("talk", "Loud and clear."));

        let res = r#"{"step_index":7,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-20T15:12:50Z","content":"ok"}"#;
        let r = parse(res);
        assert_eq!((r[0].message.kind, r[0].message.text.as_str()), ("result", "ok"));
    }
}
