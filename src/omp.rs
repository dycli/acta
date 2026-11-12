//! omp sessions: ~/.omp/agent/sessions/<cwd>/<time>_<session>.jsonl, one
//! record per line. Kept: messages of role user, the assistant's text and
//! tool calls, and tool results. Dropped: thinking, custom messages (notices
//! omp injects, such as background-job results), model and title changes.
//! Libri keeps its omp sessions in its own state folder, so these are all
//! sessions run directly.

use crate::ingest::{Format, Record, files_at, head_field, home_dir, text_of, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct Omp {
    pub root: PathBuf,
}

impl Omp {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_OMP_SESSIONS", ".omp/agent/sessions")
    }
}

impl Format for Omp {
    fn files(&self) -> Vec<PathBuf> {
        files_at(&self.root, 1, &|p| p.extension().is_some_and(|e| e == "jsonl"))
    }

    /// The session id is the file name's part after the time; the first line
    /// is a title record omp rewrites in place.
    fn begin(&self, path: &Path, _first: &[u8]) -> Option<String> {
        let stem = path.file_stem()?.to_str()?;
        Some(stem.split_once('_').map_or(stem, |(_, id)| id).to_owned())
    }

    /// The session header, after the title record, names the folder.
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
            harness: "omp",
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

    fn parse(line: &str) -> Vec<Record> {
        let mut out = Vec::new();
        Omp { root: "/o".into() }.parse(Path::new("/o/-tmp/x.jsonl"), "01a18d67", 0, line.as_bytes(), &mut out);
        out
    }

    // Lines below are from Water's omp sessions (2026-10-30, 2026-11-10), texts shortened.
    #[test]
    fn names_the_session_from_the_file() {
        let p = Path::new("/o/-tmp/2026-10-30T15-21-53-843Z_01a18d67-35b3-7466-b150-0ff2fda544f1.jsonl");
        assert_eq!(Omp { root: "/o".into() }.begin(p, b"{}\n").as_deref(), Some("01a18d67-35b3-7466-b150-0ff2fda544f1"));
    }

    #[test]
    fn keeps_words_and_tools_and_drops_thinking_and_notices() {
        let user = r#"{"type":"message","id":"61ba23bf","parentId":"3a6f0607","timestamp":"2026-10-30T15:21:54.178Z","message":{"role":"user","content":[{"type":"text","text":"Reply with the single word ready."}],"attribution":"user"}}"#;
        let r = parse(user);
        assert_eq!((r[0].message.kind, r[0].message.uid.as_str(), r[0].message.date.as_str()), ("user", "61ba23bf:0", "2026-10-30T15:21:54"));
        let reply = r#"{"type":"message","id":"4414128a","timestamp":"2026-10-30T15:21:55.874Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"The user asks for ready."},{"type":"text","text":"ready"},{"type":"toolCall","id":"toolu_01","name":"bash","arguments":{"command":"date"}}]}}"#;
        let r = parse(reply);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].message.kind, r[0].message.text.as_str()), ("talk", "ready"));
        assert_eq!((r[1].message.kind, r[1].message.text.as_str()), ("tool", r#"bash {"command":"date"}"#));
        let result = r#"{"type":"message","id":"a2fbda03","timestamp":"2026-11-10T16:58:58.826Z","message":{"role":"toolResult","toolCallId":"toolu_01","toolName":"bash","content":[{"type":"text","text":"Thu Nov 12"}]}}"#;
        assert_eq!(parse(result)[0].message.kind, "result");
        let notice = r#"{"type":"custom_message","customType":"async-result","content":"<system-notice>job done</system-notice>","id":"c1","timestamp":"2026-11-10T16:59:00.000Z"}"#;
        assert!(parse(notice).is_empty());
    }
}
