//! Claude Code session logs: ~/.claude/projects/<project>/<session>.jsonl,
//! one JSON record per line. Kept: the user's words, the assistant's text,
//! its tool calls and their results. Dropped: thinking, injected context
//! (isMeta), model-written compaction summaries, attachments and bookkeeping
//! records. Subagent logs (<session>/subagents/*.jsonl) are not read yet.

use crate::ingest::{Format, Record};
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

    fn parse(&self, _path: &Path, line: &[u8], out: &mut Vec<Record>) {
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
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{uuid}:{n}"),
            harness: "claude-code",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        match &x["message"]["content"] {
            Value::String(s) => out.push(Record { message: message(0, if kind == "user" { "user" } else { "talk" }, s.clone()), route: None }),
            Value::Array(blocks) => {
                for (n, b) in blocks.iter().enumerate() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let text = b["text"].as_str().unwrap_or("").to_owned();
                            out.push(Record { message: message(n, if kind == "user" { "user" } else { "talk" }, text), route: None });
                        }
                        Some("tool_use") => {
                            let name = b["name"].as_str().unwrap_or("");
                            // The model's own call to memory_use is what routes the session.
                            let route = (name == "memory_use" || name.ends_with("__memory_use"))
                                .then(|| b["input"]["name"].as_str().map(str::to_owned))
                                .flatten();
                            out.push(Record { message: message(n, "tool", format!("{name} {}", b["input"])), route });
                        }
                        Some("tool_result") => out.push(Record { message: message(n, "result", result_text(&b["content"])), route: None }),
                        _ => {}
                    }
                }
            }
            _ => {}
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
