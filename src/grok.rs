//! Grok Build (`grok`) sessions:
//! ~/.grok/sessions/<encoded-cwd>/<session>/updates.jsonl, an ACP
//! `session/update` stream. Because `agent_message_chunk` lines can arrive
//! chunk by chunk, the reader scans each session's `updates.jsonl` through the
//! `Table` interface keyed by file length, coalescing consecutive text chunks
//! into one `user` or `talk` message per run and extracting `tool_call` and
//! completed `tool_call_update` records. Subagent sessions are skipped via
//! `summary.json`, and Libri-owned sessions match `core_sessions.handle`.

use crate::ingest::{Record, Table, home_dir, text_of, tool_effect, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub struct Grok {
    pub root: PathBuf,
}

impl Grok {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_GROK_SESSIONS", ".grok/sessions")
    }
}

impl Table for Grok {
    fn databases(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for cwd_dir in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            if !cwd_dir.path().is_dir() {
                continue;
            }
            for sess_dir in std::fs::read_dir(cwd_dir.path()).into_iter().flatten().flatten() {
                let updates = sess_dir.path().join("updates.jsonl");
                if updates.is_file() {
                    out.push(updates);
                }
            }
        }
        out
    }

    fn session(&self, path: &Path) -> Option<String> {
        path.parent()?.file_name()?.to_str().map(str::to_owned)
    }

    fn read(&self, path: &Path, cursor: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64> {
        let Ok(meta) = std::fs::metadata(path) else { return Ok(cursor) };
        let size = meta.len() as i64;
        if size == cursor || size == 0 {
            return Ok(cursor);
        }
        let Some(sess_dir) = path.parent() else { return Ok(size) };
        let Some(dir_session) = sess_dir.file_name().and_then(|n| n.to_str()) else { return Ok(size) };

        let (cwd, is_subagent) = read_summary(sess_dir);
        if is_subagent {
            return Ok(size);
        }

        let Ok(file) = std::fs::File::open(path) else { return Ok(cursor) };
        let reader = BufReader::new(file);
        parse_updates(reader, dir_session, cwd.as_deref(), out);
        Ok(size)
    }
}

fn read_summary(sess_dir: &Path) -> (Option<String>, bool) {
    let Ok(bytes) = std::fs::read(sess_dir.join("summary.json")) else {
        return (None, false);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, false);
    };
    let cwd = v["info"]["cwd"].as_str().map(str::to_owned);
    let subagent = v["session_kind"].as_str() == Some("subagent")
        || v["parent_session_id"].as_str().is_some_and(|s| !s.is_empty());
    (cwd, subagent)
}

struct Run {
    uid: String,
    kind: &'static str,
    date: String,
    text: String,
}

fn flush_run(run: &mut Option<Run>, session: &str, cwd: Option<&str>, out: &mut Vec<Record>) {
    let Some(r) = run.take() else { return };
    if r.text.is_empty() {
        return;
    }
    let mut rec = Record::new(Message {
        uid: r.uid,
        harness: "grok",
        session: session.to_owned(),
        kind: r.kind,
        date: r.date,
        text: r.text,
    });
    rec.directory = cwd.map(str::to_owned);
    out.push(rec);
}

fn parse_updates<R: BufRead>(reader: R, fallback_session: &str, cwd: Option<&str>, out: &mut Vec<Record>) {
    let mut run: Option<Run> = None;
    let mut active_session = fallback_session.to_owned();

    for (line_no, line) in reader.lines().enumerate() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(x) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(s) = x["params"]["sessionId"].as_str().filter(|s| !s.is_empty()) {
            active_session = s.to_owned();
        }
        let date = x["timestamp_us"]
            .as_i64()
            .and_then(crate::time::from_micros)
            .or_else(|| x["params"]["_meta"]["agentTimestampMs"].as_i64().and_then(crate::time::from_millis))
            .or_else(|| x["timestamp"].as_i64().and_then(|s| crate::time::from_millis(s * 1000)));
        let Some(date) = date else { continue };

        let update = &x["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        let event_id = x["params"]["_meta"]["eventId"].as_str().map(str::to_owned).unwrap_or_else(|| format!("l{line_no}"));

        match kind {
            "user_message_chunk" | "agent_message_chunk" => {
                let msg_kind = if kind == "user_message_chunk" { "user" } else { "talk" };
                let text = chunk_text(&update["content"]);
                if text.is_empty() {
                    continue;
                }
                match &mut run {
                    Some(r) if r.kind == msg_kind => r.text.push_str(&text),
                    _ => {
                        flush_run(&mut run, &active_session, cwd, out);
                        run = Some(Run { uid: event_id, kind: msg_kind, date, text });
                    }
                }
            }
            "tool_call" => {
                flush_run(&mut run, &active_session, cwd, out);
                let call_id = update["toolCallId"].as_str().unwrap_or(&event_id);
                let name = update["_meta"]["toolName"]
                    .as_str()
                    .or_else(|| update["_meta"]["name"].as_str())
                    .or_else(|| update["name"].as_str())
                    .or_else(|| update["title"].as_str())
                    .unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let input = &update["rawInput"];
                let msg = Message {
                    uid: format!("call:{call_id}"),
                    harness: "grok",
                    session: active_session.clone(),
                    kind: "tool",
                    date,
                    text: format!("{name} {input}"),
                };
                let mut rec = if name == "use_tool" {
                    let inner_name = input["tool"].as_str().or_else(|| input["name"].as_str()).unwrap_or("");
                    let inner_args = if !input["arguments"].is_null() { &input["arguments"] } else { &input["args"] };
                    let (route, moving) = tool_effect(inner_name, inner_args);
                    Record { message: msg, route, moving, directory: None }
                } else {
                    tool_record(msg, name, input)
                };
                rec.directory = cwd.map(str::to_owned);
                out.push(rec);
            }
            "tool_call_update" => {
                let status = update["status"].as_str().unwrap_or("");
                if status != "completed" && status != "failed" {
                    continue;
                }
                flush_run(&mut run, &active_session, cwd, out);
                let call_id = update["toolCallId"].as_str().unwrap_or(&event_id);
                let text = tool_output_text(update);
                if text.is_empty() {
                    continue;
                }
                let mut rec = Record::new(Message {
                    uid: format!("res:{call_id}"),
                    harness: "grok",
                    session: active_session.clone(),
                    kind: "result",
                    date,
                    text,
                });
                rec.directory = cwd.map(str::to_owned);
                out.push(rec);
            }
            "turn_completed" => flush_run(&mut run, &active_session, cwd, out),
            _ => {}
        }
    }
    flush_run(&mut run, &active_session, cwd, out);
}

fn chunk_text(content: &Value) -> String {
    if let Some(t) = content["text"].as_str() {
        return t.to_owned();
    }
    text_of(content, "text")
}

fn tool_output_text(update: &Value) -> String {
    match &update["rawOutput"] {
        Value::String(s) if !s.is_empty() => return s.clone(),
        Value::Object(_) | Value::Array(_) => return update["rawOutput"].to_string(),
        _ => {}
    }
    let mut parts = Vec::new();
    for item in update["content"].as_array().into_iter().flatten() {
        if let Some(t) = item["content"]["text"].as_str().or_else(|| item["text"].as_str()) {
            parts.push(t);
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_chunks_and_extracts_tools() {
        let log = concat!(
            r#"{"timestamp":1797723885,"timestamp_us":1797723885425768,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Reply with just: OK"}},"_meta":{"eventId":"e1"}}}"#, "\n",
            r#"{"timestamp":1797723886,"timestamp_us":1797723886100000,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hel"}},"_meta":{"eventId":"e2"}}}"#, "\n",
            r#"{"timestamp":1797723886,"timestamp_us":1797723886200000,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"lo!"}},"_meta":{"eventId":"e3"}}}"#, "\n",
            r#"{"timestamp":1797723887,"timestamp_us":1797723887000000,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"tc1","title":"hippo2__memory_use","rawInput":{"name":"shop"}},"_meta":{"eventId":"e4"}}}"#, "\n",
            r#"{"timestamp":1797723888,"timestamp_us":1797723888000000,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc1","status":"completed","rawOutput":"switched"},"_meta":{"eventId":"e5"}}}"#, "\n",
        );
        let mut out = Vec::new();
        parse_updates(std::io::Cursor::new(log.as_bytes()), "s1", Some("/home/bridge"), &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!((out[0].message.kind, out[0].message.text.as_str()), ("user", "Reply with just: OK"));
        assert_eq!((out[1].message.kind, out[1].message.text.as_str()), ("talk", "Hello!"));
        assert_eq!((out[2].message.kind, out[2].route.as_deref()), ("tool", Some("shop")));
        assert_eq!((out[3].message.kind, out[3].message.text.as_str()), ("result", "switched"));
        assert_eq!(out[0].directory.as_deref(), Some("/home/bridge"));
    }
}
