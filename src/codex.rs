//! Codex rollouts: ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl, and the same
//! files once archived, ~/.codex/archived_sessions/. One record per line:
//! {timestamp, type, payload}. Kept: what the user typed (event_msg
//! user_message; the user-role response items also carry injected
//! instructions and environment context), the assistant's messages, its tool
//! calls and their output. Dropped: developer messages, reasoning, compaction
//! summaries and bookkeeping events. Left out whole: sessions Libri drove
//! (originator "libri"; Libri's own reader records those turns) and subagent
//! sessions (source {"subagent": ...}).

use crate::ingest::{Format, Record, files_at, home_dir, line_id, text_of, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Lines that can hold a kept record. Most of a rollout is large bookkeeping
/// (turn context, developer instructions, token counts) not worth parsing.
static KEPT: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new(r#""user_message"|"role":"assistant"|"function_call|"custom_tool_call"#).unwrap());

pub struct Codex {
    pub root: PathBuf,
}

impl Codex {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_CODEX_HOME", ".codex")
    }
}

fn rollout(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
}

impl Format for Codex {
    fn files(&self) -> Vec<PathBuf> {
        let mut out = files_at(&self.root.join("sessions"), 3, &rollout);
        out.extend(files_at(&self.root.join("archived_sessions"), 0, &rollout));
        out
    }

    fn begin(&self, _path: &Path, first: &[u8]) -> Option<String> {
        let x: Value = serde_json::from_slice(first).ok()?;
        let p = &x["payload"];
        if x["type"] != "session_meta" || p["originator"] == "libri" || p["source"].get("subagent").is_some() {
            return None;
        }
        p["id"].as_str().map(str::to_owned)
    }

    fn directory(&self, _path: &Path, first: &[u8]) -> Option<String> {
        let x: Value = serde_json::from_slice(first).ok()?;
        x["payload"]["cwd"].as_str().map(str::to_owned)
    }

    fn parse(&self, _path: &Path, session: &str, _at: u64, line: &[u8], out: &mut Vec<Record>) {
        if !KEPT.is_match(line) {
            return;
        }
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        let Some(date) = x["timestamp"].as_str().and_then(crate::time::parse) else { return };
        let p = &x["payload"];
        let message = |kind: &'static str, text: String| Message { uid: line_id(line), harness: "codex", session: session.to_owned(), kind, date: date.clone(), text };
        match (x["type"].as_str().unwrap_or(""), p["type"].as_str().unwrap_or("")) {
            ("event_msg", "user_message") => out.push(Record::new(message("user", p["message"].as_str().unwrap_or("").to_owned()))),
            ("response_item", "message") if p["role"] == "assistant" => out.push(Record::new(message("talk", text_of(&p["content"], "text")))),
            ("response_item", "function_call") => {
                let name = p["name"].as_str().unwrap_or("");
                let args = p["arguments"].as_str().unwrap_or("");
                out.push(tool_record(message("tool", format!("{name} {args}")), name, &p["arguments"]));
            }
            ("response_item", "custom_tool_call") => {
                let name = p["name"].as_str().unwrap_or("");
                out.push(tool_record(message("tool", format!("{name} {}", p["input"].as_str().unwrap_or(""))), name, &p["input"]));
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                let o = &p["output"];
                let text = match o {
                    Value::Object(_) => text_of(&o["content"], "text"),
                    _ => text_of(o, "text"),
                };
                out.push(Record::new(message("result", text)));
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
        Codex { root: "/c".into() }.parse(Path::new("/c/r.jsonl"), "019f", 0, line.as_bytes(), &mut out);
        out
    }

    // Lines below are from Water's rollouts (2026-07-10), texts shortened.
    #[test]
    fn begins_from_session_meta_and_leaves_out_libri_and_subagents() {
        let c = Codex { root: "/c".into() };
        let meta = |o: &str, s: &str| format!(r#"{{"timestamp":"2026-07-10T02:16:34.985Z","type":"session_meta","payload":{{"id":"019f49cf","cwd":"/home/max/cockpit","originator":"{o}","source":{s}}}}}"#);
        assert_eq!(c.begin(Path::new("/c/r.jsonl"), meta("codex-tui", "\"cli\"").as_bytes()).as_deref(), Some("019f49cf"));
        assert_eq!(c.directory(Path::new("/c/r.jsonl"), meta("codex-tui", "\"cli\"").as_bytes()).as_deref(), Some("/home/max/cockpit"));
        assert_eq!(c.begin(Path::new("/c/r.jsonl"), meta("libri", "\"vscode\"").as_bytes()), None);
        assert_eq!(c.begin(Path::new("/c/r.jsonl"), meta("codex_cli_rs", r#"{"subagent":{"other":"guardian"}}"#).as_bytes()), None);
    }

    #[test]
    fn keeps_typed_words_replies_and_tools_and_drops_injected_context() {
        let user = r#"{"timestamp":"2026-07-10T02:16:34.995Z","type":"event_msg","payload":{"type":"user_message","message":"launch the ship","images":[]}}"#;
        let r = parse(user);
        assert_eq!((r[0].message.kind, r[0].message.text.as_str(), r[0].message.date.as_str()), ("user", "launch the ship", "2026-07-10T02:16:34"));
        let injected = r##"{"timestamp":"2026-07-10T02:16:34.990Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /home/max/cockpit"}]}}"##;
        assert!(parse(injected).is_empty());
        let reply = r#"{"timestamp":"2026-07-10T02:16:36.786Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I'm running as GPT-5.6."}],"phase":"final_answer"}}"#;
        assert_eq!(parse(reply)[0].message.kind, "talk");
        let call = r#"{"timestamp":"2026-07-10T12:51:42.906Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}","call_id":"call_A"}}"#;
        assert_eq!(parse(call)[0].message.text, r#"exec_command {"cmd":"pwd"}"#);
        let output = r#"{"timestamp":"2026-07-10T12:51:43.196Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_A","output":"Output:\n/home/max/cockpit\n"}}"#;
        assert_eq!(parse(output)[0].message.kind, "result");
        let reasoning = r#"{"timestamp":"2026-07-10T12:51:43.196Z","type":"response_item","payload":{"type":"reasoning","summary":[]}}"#;
        assert!(parse(reasoning).is_empty());
        let use_call = r#"{"timestamp":"2026-07-10T12:51:42.906Z","type":"response_item","payload":{"type":"function_call","name":"mcp__hippo2__memory_use","arguments":"{\"name\":\"tutor\"}","call_id":"call_B"}}"#;
        assert_eq!(parse(use_call)[0].route.as_deref(), Some("tutor"));
        assert_ne!(parse(user)[0].message.uid, parse(reply)[0].message.uid);
    }
}
