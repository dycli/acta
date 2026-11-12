//! Claude Code session logs: ~/.claude/projects/<project>/<session>.jsonl,
//! one JSON record per line. Kept: the user's words, the assistant's text,
//! its tool calls and their results. Dropped: thinking, injected context
//! (isMeta), model-written compaction summaries, attachments and bookkeeping
//! records. Each record names the folder the session runs in (cwd).
//! Subagent logs (<session>/subagents/*.jsonl) are not read yet.

use crate::ingest::{Format, Record, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct ClaudeCode {
    pub root: PathBuf,
}

impl ClaudeCode {
    pub fn default_root() -> PathBuf {
        std::env::var_os("HIPPO2_CLAUDE_PROJECTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude/projects"))
    }
}

impl Format for ClaudeCode {
    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for project in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(project.path()).into_iter().flatten().flatten() {
                let p = f.path();
                if p.extension().is_some_and(|e| e == "jsonl") {
                    out.push(p);
                }
            }
        }
        out
    }

    fn parse(&self, _path: &Path, _session: &str, _at: u64, line: &[u8], out: &mut Vec<Record>) {
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        let kind = x["type"].as_str().unwrap_or("");
        if !(kind == "user" || kind == "assistant")
            || x["isMeta"].as_bool() == Some(true)
            || x["isCompactSummary"].as_bool() == Some(true)
            || x["isSidechain"].as_bool() == Some(true)
        {
            return;
        }
        let (Some(uuid), Some(session), Some(date)) = (x["uuid"].as_str(), x["sessionId"].as_str(), x["timestamp"].as_str().and_then(crate::time::parse)) else {
            return;
        };
        let start = out.len();
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{uuid}:{n}"),
            harness: "claude-code",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        match &x["message"]["content"] {
            Value::String(s) => out.push(Record::new(message(0, if kind == "user" { "user" } else { "talk" }, s.clone()))),
            Value::Array(blocks) => {
                for (n, b) in blocks.iter().enumerate() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let text = b["text"].as_str().unwrap_or("").to_owned();
                            out.push(Record::new(message(n, if kind == "user" { "user" } else { "talk" }, text)));
                        }
                        Some("tool_use") => {
                            let name = b["name"].as_str().unwrap_or("");
                            out.push(tool_record(message(n, "tool", format!("{name} {}", b["input"])), name, &b["input"]));
                        }
                        Some("tool_result") => out.push(Record::new(message(n, "result", result_text(&b["content"])))),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if let Some(cwd) = x["cwd"].as_str() {
            out[start..].iter_mut().for_each(|r| r.directory = Some(cwd.to_owned()));
        }
    }
}

fn result_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}
