//! DeepSeek Harness (`dsh`) sessions:
//! ~/.dsh/sessions/<encoded-cwd>/<session>/session.v4.jsonl.zstd (multi-frame
//! zstd-compressed JSONL, or plain `session.v4.jsonl`). Kept: `user/message`,
//! `assistant/message` text blocks, `tool/call`, and `tool/result`. Dropped:
//! reasoning blocks, stream chunks, retries, and delegated subagent sessions
//! (`delegationDepth > 0`). Uses `Table` with file byte size as cursor so
//! unchanged archives are skipped with a single `stat`.

use crate::ingest::{Record, Table, home_dir, text_of, tool_record};
use crate::store::Message;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub struct Dsh {
    pub root: PathBuf,
}

impl Dsh {
    pub fn default_root() -> PathBuf {
        home_dir("HIPPO2_DSH_SESSIONS", ".dsh/sessions")
    }
}

impl Table for Dsh {
    fn databases(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for cwd_dir in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            if !cwd_dir.path().is_dir() {
                continue;
            }
            for sess_dir in std::fs::read_dir(cwd_dir.path()).into_iter().flatten().flatten() {
                let p = sess_dir.path();
                if !p.is_dir() {
                    continue;
                }
                let zstd = p.join("session.v4.jsonl.zstd");
                if zstd.is_file() {
                    out.push(zstd);
                    continue;
                }
                let plain = p.join("session.v4.jsonl");
                if plain.is_file() {
                    out.push(plain);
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
        let fallback_session = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        let Ok(file) = std::fs::File::open(path) else { return Ok(cursor) };
        let bytes = if path.extension().is_some_and(|e| e == "zstd") {
            match decompress_all_frames(file) {
                Ok(b) => b,
                Err(_) => return Ok(cursor),
            }
        } else {
            let mut b = Vec::new();
            if BufReader::new(file).read_to_end(&mut b).is_err() {
                return Ok(cursor);
            }
            b
        };
        parse_jsonl(std::io::Cursor::new(&bytes), fallback_session, out);
        Ok(size)
    }
}

/// Decompresses concatenated zstd frames (dsh appends one frame per flush).
fn decompress_all_frames<R: Read>(reader: R) -> std::io::Result<Vec<u8>> {
    let mut br = BufReader::new(reader);
    let mut out = Vec::new();
    while !br.fill_buf()?.is_empty() {
        let mut dec = ruzstd::decoding::StreamingDecoder::new(&mut br)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        dec.read_to_end(&mut out)?;
    }
    Ok(out)
}

fn parse_jsonl<R: BufRead>(reader: R, fallback_session: &str, out: &mut Vec<Record>) {
    let mut session = fallback_session.to_owned();
    let mut cwd: Option<String> = None;

    for (line_no, line) in reader.lines().enumerate() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(x) = serde_json::from_str::<Value>(&line) else { continue };
        let kind = x["type"].as_str().unwrap_or("");
        if kind == "session" {
            if x["delegationDepth"].as_u64().unwrap_or(0) > 0 {
                return; // subagent session
            }
            if let Some(id) = x["id"].as_str().filter(|s| !s.is_empty()) {
                session = id.to_owned();
            }
            if let Some(dir) = x["cwd"].as_str().filter(|s| !s.is_empty()) {
                cwd = Some(dir.to_owned());
            }
            continue;
        }

        let Some(date) = x["time"].as_i64().and_then(crate::time::from_millis) else { continue };
        let seq = x["seq"].as_u64().map_or_else(|| format!("l{line_no}"), |s| s.to_string());
        let data = &x["data"];
        let start = out.len();
        let message = |n: usize, k: &'static str, text: String| Message {
            uid: format!("{seq}:{n}"),
            harness: "dsh",
            session: session.clone(),
            kind: k,
            date: date.clone(),
            text,
        };

        match kind {
            "user/message" => {
                let text = text_of(&data["content"], "text");
                if !text.is_empty() {
                    out.push(Record::new(message(0, "user", text)));
                }
            }
            "assistant/message" => {
                for (n, b) in data["message"]["content"].as_array().into_iter().flatten().enumerate() {
                    if b["type"].as_str() == Some("text")
                        && let Some(t) = b["text"].as_str().filter(|s| !s.is_empty())
                    {
                        out.push(Record::new(message(n, "talk", t.to_owned())));
                    }
                }
            }
            "tool/call" => {
                let name = data["name"].as_str().unwrap_or("");
                if !name.is_empty() {
                    let args = &data["arguments"];
                    out.push(tool_record(message(0, "tool", format!("{name} {args}")), name, args));
                }
            }
            "tool/result" => {
                let text = text_of(&data["message"]["content"], "text");
                if !text.is_empty() {
                    out.push(Record::new(message(0, "result", text)));
                }
            }
            _ => {}
        }

        if let Some(ref dir) = cwd {
            out[start..].iter_mut().for_each(|r| r.directory = Some(dir.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dsh_events_and_skips_delegated_subagents() {
        let log = concat!(
            r#"{"type":"session","version":4,"id":"s-dsh","createdAt":1797428435424,"cwd":"/home/bridge","delegationDepth":0}"#, "\n",
            r#"{"type":"user/message","seq":10,"time":1797428439717,"data":{"content":[{"type":"text","text":"hello dsh"}]}}"#, "\n",
            r#"{"type":"assistant/message","seq":15,"time":1797428445307,"data":{"message":{"role":"assistant","content":[{"type":"reasoning","text":"hmm"},{"type":"text","text":"hi back"}]}}}"#, "\n",
            r#"{"type":"tool/call","seq":16,"time":1797428445307,"data":{"name":"hippo2__memory_use","arguments":"{\"name\":\"scratch\"}"}}"#, "\n",
            r#"{"type":"tool/result","seq":19,"time":1797428445412,"data":{"message":{"role":"tool","content":[{"type":"text","text":"ok"}]}}}"#, "\n",
        );
        let mut out = Vec::new();
        parse_jsonl(std::io::Cursor::new(log.as_bytes()), "fallback", &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!((out[0].message.session.as_str(), out[0].message.kind, out[0].message.text.as_str()), ("s-dsh", "user", "hello dsh"));
        assert_eq!((out[1].message.kind, out[1].message.text.as_str()), ("talk", "hi back"));
        assert_eq!((out[2].message.kind, out[2].route.as_deref()), ("tool", Some("scratch")));
        assert_eq!((out[3].message.kind, out[3].message.text.as_str()), ("result", "ok"));
        assert_eq!(out[0].directory.as_deref(), Some("/home/bridge"));

        let sub = concat!(
            r#"{"type":"session","version":4,"id":"s-sub","createdAt":1797428435424,"cwd":"/home/bridge","delegationDepth":1}"#, "\n",
            r#"{"type":"user/message","seq":1,"time":1797428439717,"data":{"content":[{"type":"text","text":"ignored"}]}}"#, "\n",
        );
        let mut sub_out = Vec::new();
        parse_jsonl(std::io::Cursor::new(sub.as_bytes()), "s-sub", &mut sub_out);
        assert!(sub_out.is_empty());
    }
}
