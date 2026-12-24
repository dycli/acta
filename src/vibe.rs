//! Mistral Vibe (`vibe`) unified session store:
//! ~/.vibe/logs/session/unified/<session>/CURRENT points to the latest
//! generation (`generations/<gen>/manifest.json`), whose `checkpoint.chunks`
//! list names content-addressed message chunks under `chunks/<hash>.json`.
//! Uses `Table` with `snapshot_sequence` as cursor so unchanged sessions are
//! skipped after reading the tiny `CURRENT` file. Subagent sessions
//! (`meta.json` `parent_session_id != null`) are skipped.

use crate::ingest::{Record, Table, home_dir, text_of, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

type SeenEntry = (i64, u64, Option<SystemTime>);
static SEEN: LazyLock<Mutex<HashMap<PathBuf, SeenEntry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct Vibe {
    pub root: PathBuf,
}

impl Vibe {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_VIBE_SESSIONS", ".vibe/logs/session/unified")
    }
}

impl Table for Vibe {
    fn databases(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let current = entry.path().join("CURRENT");
            if current.is_file() {
                out.push(current);
            }
        }
        out
    }

    fn session(&self, current_path: &Path) -> Option<String> {
        current_path.parent()?.file_name()?.to_str().map(str::to_owned)
    }

    fn read(&self, current_path: &Path, cursor: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64> {
        let sig = std::fs::metadata(current_path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        if let Some((len, mtime)) = sig
            && SEEN.lock().ok().is_some_and(|m| m.get(current_path) == Some(&(cursor, len, mtime)))
        {
            return Ok(cursor);
        }
        let Ok(cur_bytes) = std::fs::read(current_path) else { return Ok(cursor) };
        let Ok(cur) = serde_json::from_slice::<Value>(&cur_bytes) else { return Ok(cursor) };
        let seq = cur["snapshot_sequence"].as_i64().unwrap_or(0);
        if seq <= 0 || seq == cursor {
            if let Some((len, mtime)) = sig
                && let Ok(mut m) = SEEN.lock()
            {
                m.insert(current_path.to_path_buf(), (cursor, len, mtime));
            }
            return Ok(cursor);
        }
        let Some(sess_dir) = current_path.parent() else { return Ok(seq) };
        let Some(generation) = cur["generation"].as_str() else { return Ok(seq) };
        let Some(session) = cur["session_id"].as_str().or_else(|| sess_dir.file_name().and_then(|n| n.to_str())) else {
            return Ok(seq);
        };

        let meta_val = std::fs::read(sess_dir.join("meta.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        if meta_val["parent_session_id"].as_str().is_some_and(|s| !s.is_empty()) {
            return Ok(seq);
        }
        let cwd = meta_val["environment"]["working_directory"]
            .as_str()
            .or_else(|| meta_val["origin_directory"].as_str())
            .map(str::to_owned);
        let fallback_date = meta_val["start_time"]
            .as_str()
            .and_then(crate::time::parse)
            .or_else(|| meta_val["end_time"].as_str().and_then(crate::time::parse))
            .unwrap_or_else(|| "1970-01-01T00:00:00".to_owned());

        let manifest_path = sess_dir.join("generations").join(generation).join("manifest.json");
        let Ok(m_bytes) = std::fs::read(&manifest_path) else { return Ok(cursor) };
        let Ok(manifest) = serde_json::from_slice::<Value>(&m_bytes) else { return Ok(cursor) };
        let chunks: Vec<&str> = manifest["checkpoint"]["chunks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if chunks.is_empty() {
            return Ok(seq);
        }

        let turn_dates = read_turn_dates(&sess_dir.join("history-index"));
        for hash in chunks {
            let chunk_path = sess_dir.join("chunks").join(format!("{hash}.json"));
            let Ok(c_bytes) = std::fs::read(&chunk_path) else { continue };
            let Ok(items) = serde_json::from_slice::<Value>(&c_bytes) else { continue };
            parse_chunk(hash, &items, session, cwd.as_deref(), &turn_dates, &fallback_date, out);
        }
        Ok(seq)
    }
}

fn read_turn_dates(history_index_dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in std::fs::read_dir(history_index_dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { continue };
        for row in v["entries"].as_array().into_iter().flatten() {
            let Some(arr) = row.as_array() else { continue };
            let Some(turn_id) = arr.get(3).and_then(Value::as_str) else { continue };
            let Some(ms) = arr.get(4).and_then(Value::as_i64) else { continue };
            if !map.contains_key(turn_id)
                && let Some(date) = crate::time::from_millis(ms)
            {
                map.insert(turn_id.to_owned(), date);
            }
        }
    }
    map
}

fn parse_chunk(
    hash: &str,
    items: &Value,
    session: &str,
    cwd: Option<&str>,
    turn_dates: &HashMap<String, String>,
    fallback_date: &str,
    out: &mut Vec<Record>,
) {
    let short_hash = &hash[..hash.len().min(16)];
    for (idx, item) in items.as_array().into_iter().flatten().enumerate() {
        let msg = &item["message"];
        let role = msg["role"].as_str().unwrap_or("");
        let date = item["turn_id"]
            .as_str()
            .and_then(|t| turn_dates.get(t))
            .map(String::as_str)
            .unwrap_or(fallback_date)
            .to_owned();
        let start = out.len();
        let message = |n: usize, kind: &'static str, text: String| Message {
            uid: format!("{short_hash}:{idx}:{n}"),
            harness: "vibe",
            session: session.to_owned(),
            kind,
            date: date.clone(),
            text,
        };
        match role {
            "user" => {
                let text = text_of(&msg["content"], "text");
                if !text.is_empty() {
                    out.push(Record::new(message(0, "user", text)));
                }
            }
            "tool" => {
                let text = text_of(&msg["content"], "text");
                if !text.is_empty() {
                    out.push(Record::new(message(0, "result", text)));
                }
            }
            "assistant" => {
                for (n, b) in msg["content"].as_array().into_iter().flatten().enumerate() {
                    match b["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = b["text"].as_str().filter(|s| !s.is_empty()) {
                                out.push(Record::new(message(n, "talk", t.to_owned())));
                            }
                        }
                        Some("tool_call") => {
                            let name = b["name"].as_str().unwrap_or("");
                            if !name.is_empty() {
                                let args = if !b["arguments"]["value"].is_null() {
                                    &b["arguments"]["value"]
                                } else {
                                    &b["arguments"]["raw"]
                                };
                                out.push(tool_record(message(n, "tool", format!("{name} {args}")), name, args));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if let Some(dir) = cwd {
            out[start..].iter_mut().for_each(|r| r.directory = Some(dir.to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_vibe_chunk_and_routes_memory_use() {
        let items = json!([
            {
                "turn_id": "t1",
                "message": {"role": "user", "content": [{"text": "switch to researcher"}]}
            },
            {
                "turn_id": "t1",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "reasoning", "content": [{"type": "text", "text": "thinking"}]},
                        {"type": "text", "text": "Switching now."},
                        {"type": "tool_call", "id": "c1", "name": "hippo2_memory_use", "arguments": {"type": "json", "raw": "{\"name\":\"researcher\"}", "value": {"name": "researcher"}}}
                    ]
                }
            },
            {
                "turn_id": "t1",
                "message": {"role": "tool", "name": "hippo2_memory_use", "content": [{"text": "ok"}]}
            }
        ]);
        let mut dates = HashMap::new();
        dates.insert("t1".to_owned(), "2026-12-20T10:00:00".to_owned());
        let mut out = Vec::new();
        parse_chunk("abcdef0123456789ffff", &items, "v1", Some("/home/bridge"), &dates, "2026-12-20T09:00:00", &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!((out[0].message.kind, out[0].message.text.as_str(), out[0].message.date.as_str()), ("user", "switch to researcher", "2026-12-20T10:00:00"));
        assert_eq!((out[1].message.kind, out[1].message.text.as_str()), ("talk", "Switching now."));
        assert_eq!((out[2].message.kind, out[2].route.as_deref()), ("tool", Some("researcher")));
        assert_eq!((out[3].message.kind, out[3].message.text.as_str()), ("result", "ok"));
    }
}
