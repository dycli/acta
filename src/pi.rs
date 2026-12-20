//! Pi coding agent sessions: ~/.pi/agent/sessions/<cwd>/<time>_<session>.jsonl,
//! one record per line. Same JSONL message schema as omp: messages of role
//! user, assistant text and toolCall blocks, and toolResult.

use crate::ingest::{Format, Record, files_at, head_field, home_dir, text_of, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct Pi {
    pub root: PathBuf,
}

impl Pi {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_PI_SESSIONS", ".pi/agent/sessions")
    }
}

impl Format for Pi {
    fn files(&self) -> Vec<PathBuf> {
        files_at(&self.root, 1, &|p| p.extension().is_some_and(|e| e == "jsonl"))
    }

    fn begin(&self, path: &Path, _first: &[u8]) -> Option<String> {
        let stem = path.file_stem()?.to_str()?;
        Some(stem.split_once('_').map_or(stem, |(_, id)| id).to_owned())
    }

    fn directory(&self, path: &Path, _first: &[u8]) -> Option<String> {
        head_field(path, "cwd")
    }

    fn parse(&self, _path: &Path, session: &str, _at: u64, line: &[u8], out: &mut Vec<Record>) {
        let Ok(x) = serde_json::from_slice::<Value>(line) else { return };
        if x["type"] != "message" {
            return;
        }
        let (Some(id), Some(date)) = (x["id"].as_str(), x["timestamp"].as_str().and_then(crate::time::parse)) else { return };
        let m = &x["message"];
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{id}:{n}"),
            harness: "pi",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        match m["role"].as_str().unwrap_or("") {
            "user" => out.push(Record::new(message(0, "user", text_of(&m["content"], "text")))),
            "toolResult" => out.push(Record::new(message(0, "result", text_of(&m["content"], "text")))),
            "assistant" => {
                for (n, b) in m["content"].as_array().into_iter().flatten().enumerate() {
                    match b["type"].as_str() {
                        Some("text") => out.push(Record::new(message(n, "talk", b["text"].as_str().unwrap_or("").to_owned()))),
                        Some("toolCall") => {
                            let name = b["name"].as_str().unwrap_or("");
                            out.push(tool_record(message(n, "tool", format!("{name} {}", b["arguments"])), name, &b["arguments"]));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_messages_and_names_session() {
        let pi = Pi { root: "/p".into() };
        let p = Path::new("/p/-tmp/2026-11-24T00-00-00-000Z_abc123.jsonl");
        assert_eq!(pi.begin(p, b"{}\n").as_deref(), Some("abc123"));
        let mut out = Vec::new();
        let line = r#"{"type":"message","id":"m1","timestamp":"2026-11-24T00:00:01Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"done"},{"type":"toolCall","name":"hippo2_memory_use","arguments":{"name":"jobs"}}]}}"#;
        pi.parse(p, "abc123", 0, line.as_bytes(), &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].message.harness, out[0].message.kind, out[0].message.text.as_str()), ("pi", "talk", "done"));
        assert_eq!(out[1].route.as_deref(), Some("jobs"));
    }
}
