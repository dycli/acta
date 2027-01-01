//! `acta mcp`: a stdio MCP server (newline-delimited JSON-RPC 2.0) with the
//! read-only tools (`recall`, `recent`, `open`, `around`, `timeline`, `day`,
//! `grep`) and `memory_use` / `memory_move`.
//!
//! Keeps persistent read-only WAL connections per memory so SQLite's page
//! cache and prepared statements stay hot across back-to-back tool calls.

use crate::search::{Memory, profile_sessions, split_args};
use crate::store;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};

pub const RULES: &str = "\
This server is the long-term memory: every past conversation kept word for word and searchable. Nothing in it is model-written.

Tools:
- `recent`: instant map of the newest sessions (time, harness, first & last message). First move for 'get caught up', 'what did we work on recently?', or finding a recent thread.
- `recall`: hybrid conversation-first search (best + latest matches, the user's own messages, tool output, days the subject came up). Use crisp words the chat would use: names, ids, file names. Supports typed params (`from`, `to`, `on`, `kind`, `order`, `n`, `memory`) AND inline flags (`'exact phrase'`, `//` for a second search in one call, `--on DATE`, `--from X --to Y`, `--kind user`, `--new`, `--old`).
- `open`: read full messages (plus message before and 3 after) when a `recall` hit is a `[part]` or one-line match.
- `around`: one-line skim of k messages either side of a message, tool traffic included.
- `timeline`: each day a subject came up with that day's best match.
- `day`: one day's conversation, one line per message.
- `grep`: case-insensitive regex search (newest first), supporting `from`, `to`, `on`, `kind`, `n`, `memory`. Best for exact identifiers, commit hashes, URLs, or config keys.

Memories: this session files to memory '{memory}' and reads from it until `memory_use(name)` is called. Available memories: {memories}. Any read tool also accepts an optional `memory` parameter to peek another memory read-only without changing where this session files. Use `memory_move(from_id, to_id, memory)` if turns went to the wrong memory.

How to answer from memory:
1. If the recent thread holds the answer whole, answer with no tool call.
2. For recent context/catch-up, call `recent`. For facts/decisions/history, call `recall` once; top hits already include rich context so only call `open` if the hit you rely on is truncated (`[part]`) or a one-liner.
3. State ids, names, numbers, dates and quotes only as read.
4. A spelling line means near spellings were searched: verify the matches are the thing meant. A renamed subject: give the current name and note it was renamed.
5. The latest word wins. Check LATEST MATCHES and follow-ups; distinguish planned, built, pushed, merged, deployed and verified.
6. A named time means search inside it and answer about that time.
7. If little turns up, try synonyms or check a cross-memory hint; if the chat does not support the premise, say so. Never guess.";

fn tools() -> Value {
    let s = |props: Value, req: &[&str]| json!({"type": "object", "properties": props, "required": req});
    let mut list = json!([
        {"name": "recall", "description": "Search the conversation history. First move for anything not in the recent thread.",
         "inputSchema": s(json!({
             "query": {"type": "string", "description": "Words, 'exact phrases', or // for a second search in one call. Inline flags (--on, --from, --to, --kind, --new, --old) also work."},
             "from": {"type": "string", "description": "Optional start date (YYYY-MM-DD) or message id"},
             "to": {"type": "string", "description": "Optional end date (YYYY-MM-DD) or message id"},
             "on": {"type": "string", "description": "Optional single date (YYYY-MM-DD)"},
             "kind": {"type": "string", "description": "Optional comma-separated kinds (e.g. 'user', 'talk', 'tool,result')"},
             "order": {"type": "string", "enum": ["best", "new", "old"], "description": "Sort order for results (default 'best')"},
             "n": {"type": "integer", "description": "Number of best matches (default 5)"},
             "all": {"type": "boolean", "description": "Include scheduled cron and swarm-worker turns at full weight (default false: human conversations rank first)"},
             "profile": {"type": "string", "description": "Optional d2 profile name to softly boost (defaults to D2_SESSION / ACTA_PROFILE)"},
             "memory": {"type": "string", "description": "Optional memory to peek read-only (e.g. 'researcher') without switching this session's filing memory"}
         }), &["query"])},
        {"name": "recent", "description": "Fast map of the newest sessions (timestamps, harness, first & last message). Best first move to get caught up or locate a recent thread.",
         "inputSchema": s(json!({
             "hours": {"type": "integer", "description": "Look back this many hours (default 72; 0 for all time)"},
             "limit": {"type": "integer", "description": "Max sessions to show (default 15, max 40)"},
             "memory": {"type": "string", "description": "Optional memory to peek read-only"}
         }), &[])},
        {"name": "open", "description": "Read messages whole, each with the message before and the three after.",
         "inputSchema": s(json!({
             "ids": {"type": "array", "items": {"type": "integer"}},
             "at": {"type": "integer", "description": "character offset to continue a long message"},
             "memory": {"type": "string", "description": "Optional memory to read from"}
         }), &["ids"])},
        {"name": "around", "description": "A one-line skim of the k messages either side of a message, tool traffic included.",
         "inputSchema": s(json!({
             "id": {"type": "integer"},
             "k": {"type": "integer"},
             "memory": {"type": "string", "description": "Optional memory to read from"}
         }), &["id"])},
        {"name": "timeline", "description": "Each day a subject came up, with that day's best match.",
         "inputSchema": s(json!({
             "query": {"type": "string"},
             "from": {"type": "string", "description": "Optional start date (YYYY-MM-DD)"},
             "to": {"type": "string", "description": "Optional end date (YYYY-MM-DD)"},
             "memory": {"type": "string", "description": "Optional memory to peek read-only"}
         }), &["query"])},
        {"name": "day", "description": "One day's conversation, one line a message.",
         "inputSchema": s(json!({
             "date": {"type": "string", "description": "YYYY-MM-DD"},
             "page": {"type": "integer"},
             "all": {"type": "boolean", "description": "include tool calls and output"},
             "memory": {"type": "string", "description": "Optional memory to read from"}
         }), &["date"])},
        {"name": "grep", "description": "Messages matching a regular expression (case-insensitive), newest first. Accelerated for literal identifiers/phrases.",
         "inputSchema": s(json!({
             "pattern": {"type": "string"},
             "from": {"type": "string", "description": "Optional start date (YYYY-MM-DD) or message id"},
             "to": {"type": "string", "description": "Optional end date (YYYY-MM-DD) or message id"},
             "on": {"type": "string", "description": "Optional single date (YYYY-MM-DD)"},
             "kind": {"type": "string", "description": "Optional comma-separated kinds"},
             "n": {"type": "integer", "description": "Max matches per section (default 12)"},
             "memory": {"type": "string", "description": "Optional memory to peek read-only"}
         }), &["pattern"])},
        {"name": "memory_use", "description": "Switch this session to an existing named memory (main, researcher, ...): its turns are filed there and reads come from there until switched again. Pass create=true only to create a brand-new memory.",
         "inputSchema": s(json!({
             "name": {"type": "string", "description": "lower-case letters, digits, dashes"},
             "create": {"type": "boolean", "description": "Must be true to create a new memory that does not yet exist (default false)"}
         }), &["name"])},
        {"name": "memory_move", "description": "Refile messages of one session that went to the wrong memory: from_id through to_id (ids as recall and open show them, in the memory this session reads) move to the named memory. The move is recorded as an event; nothing is deleted.",
         "inputSchema": s(json!({"from_id": {"type": "integer"}, "to_id": {"type": "integer"}, "memory": {"type": "string", "description": "the memory to move them to"}}), &["from_id", "to_id", "memory"])}
    ]);
    // A host that asks before tools with effects (Codex's "writes" mode) lets
    // the reads through; memory_use and memory_move refile, never delete.
    for t in list.as_array_mut().into_iter().flatten() {
        let refiles = t["name"].as_str().is_some_and(|n| n.starts_with("memory_"));
        t["annotations"] = json!({"readOnlyHint": !refiles, "destructiveHint": false, "openWorldHint": false});
    }
    list
}

/// Persistent read-only connection pool so SQLite's page cache and prepared
/// statements survive across calls inside an MCP session.
#[derive(Default)]
pub struct Pool {
    conns: HashMap<String, Connection>,
}

impl Pool {
    fn get(&mut self, name: &str) -> Result<Option<&Connection>, String> {
        if !self.conns.contains_key(name) {
            match store::open_read(name) {
                Ok(Some(c)) => {
                    self.conns.insert(name.to_owned(), c);
                }
                Ok(None) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(self.conns.get(name))
    }
}

/// Default byte cap for MCP `recall` responses so normal queries stay inline
/// inside harness tool-output limits (e.g. `agy`'s ~10 KB spill threshold).
const MCP_RECALL_BUDGET: usize = 8_400;

fn push_typed_filters(args: &mut Vec<String>, a: &Value) {
    for (field, flag) in [("on", "--on"), ("from", "--from"), ("to", "--to"), ("kind", "--kind")] {
        if let Some(v) = a[field].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            args.push(flag.into());
            args.push(v.to_owned());
        }
    }
    if let Some(n) = a["n"].as_u64() {
        args.push("--n".into());
        args.push(n.to_string());
    }
    match a["order"].as_str() {
        Some("new") => args.push("--new".into()),
        Some("old") => args.push("--old".into()),
        _ => {}
    }
}

/// Splits `raw_q` on `//` and applies typed MCP filter params to **every**
/// clause (unless that clause already specifies the same flag inline).
fn recall_args(raw_q: &str, a: &Value) -> Vec<String> {
    let mut clauses: Vec<Vec<String>> = vec![vec![]];
    for tok in split_args(raw_q) {
        if tok == "//" {
            clauses.push(vec![]);
        } else {
            clauses.last_mut().unwrap().push(tok);
        }
    }
    let mut out = Vec::new();
    for (idx, mut clause) in clauses.into_iter().enumerate() {
        if idx > 0 {
            out.push("//".into());
        }
        for (field, flag) in [("on", "--on"), ("from", "--from"), ("to", "--to"), ("kind", "--kind")] {
            if let Some(v) = a[field].as_str().map(str::trim).filter(|s| !s.is_empty())
                && !clause.iter().any(|t| t == flag)
            {
                clause.push(flag.into());
                clause.push(v.to_owned());
            }
        }
        if let Some(n) = a["n"].as_u64()
            && !clause.iter().any(|t| t == "--n")
        {
            clause.push("--n".into());
            clause.push(n.to_string());
        }
        if !clause.iter().any(|t| t == "--new" || t == "--old") {
            match a["order"].as_str() {
                Some("new") => clause.push("--new".into()),
                Some("old") => clause.push("--old".into()),
                _ => {}
            }
        }
        if a["all"].as_bool() == Some(true) && !clause.iter().any(|t| t == "--all") {
            clause.push("--all".into());
        }
        out.extend(clause);
    }
    out
}

pub fn call(memory: &mut String, name: &str, a: &Value) -> Result<String, String> {
    let mut pool = Pool::default();
    call_with(&mut pool, memory, name, a)
}

pub fn call_with(pool: &mut Pool, memory: &mut String, name: &str, a: &Value) -> Result<String, String> {
    if name == "memory_use" {
        let to = a["name"].as_str().unwrap_or("").trim().to_lowercase();
        if !store::valid_name(&to) {
            return Err(format!("'{to}' is not a memory name: lower-case letters, digits and dashes"));
        }
        let known = store::memories();
        let create = a["create"].as_bool().unwrap_or(false);
        let exists = to == crate::ingest::DEFAULT_MEMORY || known.contains(&to);
        if !exists && !create {
            let list = if known.is_empty() { "(none)".to_owned() } else { known.join(", ") };
            return Err(format!(
                "memory '{to}' does not exist (available: {list}). Pass create=true only if you intentionally want to create a new memory."
            ));
        }
        *memory = to;
        let state = if exists { "existing" } else { "new; it is created when this session's next turn is filed" };
        return Ok(format!("This session now files to and reads from memory '{memory}' ({state}). Memories: {}", known.join(", ")));
    }
    if name == "memory_move" {
        return check_move(memory, a);
    }

    let explicit_mem = a["memory"].as_str().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let target = match explicit_mem.as_deref() {
        Some(m) => {
            if !store::valid_name(m) {
                return Err(format!("'{m}' is not a memory name: lower-case letters, digits and dashes"));
            }
            m
        }
        None => memory.as_str(),
    };
    let spell = std::env::var("ACTA_OFF").map_or(true, |v| !v.split(',').any(|x| x == "spell"));

    if name == "recall" {
        let raw_q = a["query"].as_str().unwrap_or("");
        let qargs = recall_args(raw_q, a);
        let active_profile = a["profile"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| std::env::var("ACTA_PROFILE").ok().filter(|s| !s.trim().is_empty()))
            .or_else(|| std::env::var("D2_SESSION").ok().filter(|s| !s.trim().is_empty()));
        let boost = active_profile.as_deref().map(profile_sessions).filter(|s| !s.is_empty());
        let (mut out, strong) = match pool.get(target)? {
            Some(c) => Memory::new(c, spell)
                .recall_with_opts(qargs.clone(), Some(MCP_RECALL_BUDGET), boost.as_ref())
                .map_err(|e| format!("recall could not do that ({e})"))?,
            None => (missing_memory_msg(target) + "\n", 0),
        };
        // If active memory had 0 strong matches and no explicit memory was requested,
        // peek other existing memories strictly on the original query (no unquoted
        // phrase fallback) so cross-memory hints stay high-signal.
        if strong == 0 && explicit_mem.is_none() && !raw_q.trim().is_empty() {
            let mut hints = Vec::new();
            for other in store::memories() {
                if other == target {
                    continue;
                }
                if let Ok(Some(oc)) = pool.get(&other)
                    && let Ok(n) = Memory::new(oc, false).quick_hits(&qargs)
                    && n > 0
                {
                    hints.push(format!("{n} strong matches in memory '{other}'"));
                }
            }
            if !hints.is_empty() {
                out.push_str(&format!("(hint: {} — call recall with memory='NAME' to peek read-only)\n", hints.join("; ")));
            }
        }
        return Ok(out);
    }

    let Some(c) = pool.get(target)? else {
        return Ok(missing_memory_msg(target));
    };
    let m = Memory::new(c, spell);
    let r = match name {
        "recent" => {
            let hours = a["hours"].as_i64().unwrap_or(72);
            let limit = a["limit"].as_u64().unwrap_or(15) as usize;
            m.recent(hours, limit)
        }
        "open" => m.open(&a["ids"].as_array().map(|v| v.iter().filter_map(Value::as_i64).collect::<Vec<_>>()).unwrap_or_default(), a["at"].as_u64().unwrap_or(0) as usize),
        "around" => m.around(a["id"].as_i64().unwrap_or(0), a["k"].as_u64().unwrap_or(5) as usize),
        "timeline" => {
            let mut qargs = split_args(a["query"].as_str().unwrap_or(""));
            push_typed_filters(&mut qargs, a);
            m.timeline(qargs)
        }
        "day" => m.day(a["date"].as_str().unwrap_or(""), a["page"].as_u64().unwrap_or(1) as usize, a["all"].as_bool().unwrap_or(false)),
        "grep" => {
            let mut gargs = Vec::new();
            push_typed_filters(&mut gargs, a);
            let pat = a["pattern"].as_str().unwrap_or("");
            if !pat.is_empty() {
                gargs.push(pat.to_owned());
            }
            m.grep(gargs)
        }
        _ => return Err(format!("no such tool: {name}")),
    };
    r.map_err(|e| format!("{name} could not do that ({e})"))
}

fn missing_memory_msg(target: &str) -> String {
    let known = store::memories();
    if known.is_empty() {
        format!("memory '{target}' holds nothing yet")
    } else {
        format!("memory '{target}' does not exist (available: {})", known.join(", "))
    }
}

/// The daemon carries out a move when it files this call from the session's
/// log; here the call is only checked, so the model hears what will move.
fn check_move(memory: &str, a: &Value) -> Result<String, String> {
    let to = a["memory"].as_str().unwrap_or("").trim().to_lowercase();
    let (Some(from_id), Some(to_id)) = (a["from_id"].as_i64(), a["to_id"].as_i64()) else {
        return Err("memory_move needs from_id and to_id".into());
    };
    if !store::valid_name(&to) {
        return Err(format!("'{to}' is not a memory name: lower-case letters, digits and dashes"));
    }
    if to == memory {
        return Err(format!("those messages are already in '{memory}'"));
    }
    let Ok(Some(c)) = store::open_read(memory) else { return Err(format!("memory '{memory}' holds nothing yet")) };
    let session = |i: i64| c.query_row("select session from m where i=?", [i], |r| r.get::<_, String>(0)).ok();
    let (Some(s1), Some(s2)) = (session(from_id), session(to_id)) else {
        return Err(format!("{from_id} or {to_id} is not a message in '{memory}'"));
    };
    if s1 != s2 {
        return Err("from_id and to_id are in different sessions; move each session's part separately".into());
    }
    let n: i64 = c
        .query_row("select count(*) from m where session=? and i between ? and ?", rusqlite::params![s1, from_id.min(to_id), from_id.max(to_id)], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(format!("{n} messages ({from_id} to {to_id}) move from '{memory}' to '{to}' once this call is filed, within seconds. They get new ids there."))
}

fn latest_assignment(c: &rusqlite::Connection, session: &str) -> Option<String> {
    c.query_row(
        "select memory from assignments where session=? order by date desc, rowid desc limit 1",
        [session],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .filter(|m| store::valid_name(m))
}

fn core_session_memory(c: &rusqlite::Connection, session: &str) -> Option<String> {
    c.query_row("select memory from core_sessions where id=?", [session], |r| {
        r.get::<_, Option<String>>(0)
    })
    .ok()
    .flatten()
    .map(|m| m.trim().to_lowercase())
    .filter(|m| store::valid_name(m))
}

fn resumed_memory_from(
    state_db: &std::path::Path,
    libri_session: Option<&str>,
    libri_core: Option<&crate::libri_core::Core>,
    claude_session: Option<&str>,
) -> Option<String> {
    let libri_session = libri_session.filter(|s| !s.is_empty());
    let claude_session = claude_session.filter(|s| !s.is_empty());
    if libri_session.is_none() && claude_session.is_none() {
        return None;
    }
    let db = rusqlite::Connection::open_with_flags(
        state_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()
    .inspect(|c| {
        let _ = c.busy_timeout(std::time::Duration::from_secs(2));
    });
    if let Some(session) = libri_session
        && let Some(m) = db
            .as_ref()
            .and_then(|c| latest_assignment(c, session))
            .or_else(|| libri_core.and_then(|core| core.session_memory(session)))
            .or_else(|| db.as_ref().and_then(|c| core_session_memory(c, session)))
    {
        return Some(m);
    }
    if let Some(session) = claude_session {
        return db.as_ref().and_then(|c| latest_assignment(c, session));
    }
    None
}

/// The memory a session belongs to: for a Libri core session (LIBRI_SESSION),
/// its latest assignment event in state.db if any, else `labels.memory` from
/// the live core (`GET /v1/sessions/{id}` when LIBRI_SOCKET and LIBRI_TOKEN
/// are set), else its `core_sessions.memory` row in state.db; otherwise a
/// resumed Claude Code session's latest assignment (CLAUDE_CODE_SESSION_ID).
fn resumed_memory() -> Option<String> {
    let libri = std::env::var("LIBRI_SESSION").ok();
    let core = match (std::env::var_os("LIBRI_SOCKET"), std::env::var("LIBRI_TOKEN")) {
        (Some(socket), Ok(token)) => {
            let token = token.trim();
            (!socket.is_empty() && !token.is_empty())
                .then(|| crate::libri_core::Core::new(std::path::PathBuf::from(socket), token.to_owned()))
        }
        _ => None,
    };
    let claude = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    resumed_memory_from(&store::home().join("state.db"), libri.as_deref(), core.as_ref(), claude.as_deref())
}

fn starting_memory_with(named: Option<&str>, resumed: impl FnOnce() -> Option<String>) -> String {
    named
        .map(|m| m.trim().to_lowercase())
        .filter(|m| store::valid_name(m))
        .or_else(resumed)
        .unwrap_or_else(|| crate::ingest::DEFAULT_MEMORY.to_owned())
}

/// The memory a host that runs the harness names for it (ACTA_MEMORY: d2 or
/// Libri sets it for a named memory's chat and workers), else the one a resumed
/// or labelled session belongs to, else main.
fn starting_memory() -> String {
    let named = std::env::var("ACTA_MEMORY").ok();
    starting_memory_with(named.as_deref(), resumed_memory)
}

pub fn serve() -> std::io::Result<()> {
    let mut memory = starting_memory();
    let mut pool = Pool::default();
    let stdin = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue }; // a notification
        let p = &req["params"];
        let reply = match req["method"].as_str().unwrap_or("") {
            "initialize" => {
                let mems = store::memories();
                let mem_list = if mems.is_empty() { memory.clone() } else { mems.join(", ") };
                json!({"result": {
                    "protocolVersion": p["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "acta", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": RULES.replace("{memory}", &memory).replace("{memories}", &mem_list)}})
            }
            "ping" => json!({"result": {}}),
            "tools/list" => json!({"result": {"tools": tools()}}),
            "tools/call" => {
                let (text, err) = match call_with(&mut pool, &mut memory, p["name"].as_str().unwrap_or(""), &p["arguments"]) {
                    Ok(t) => (t, false),
                    Err(t) => (t, true),
                };
                json!({"result": {"content": [{"type": "text", "text": text}], "isError": err}})
            }
            m => json!({"error": {"code": -32601, "message": format!("method not found: {m}")}}),
        };
        let mut reply = reply;
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = id;
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};

    #[test]
    fn resolves_starting_and_resumed_memory_from_core_sessions_and_assignments() {
        let dir = std::env::temp_dir().join(format!("acta-test-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(crate::ingest::STATE_SCHEMA).unwrap();
        c.execute(
            "insert into core_sessions(id, handle, ephemeral, cwd, memory) values(?,?,?,?,?)",
            params!["ses_tutor", "h1", 0, "/w", "tutor"],
        )
        .unwrap();
        c.execute(
            "insert into core_sessions(id, handle, ephemeral, cwd, memory) values(?,?,?,?,?)",
            params!["ses_bad", "h2", 0, "/w", "bad_name"],
        )
        .unwrap();
        c.execute(
            "insert into core_sessions(id, handle, ephemeral, cwd, memory) values(?,?,?,?,?)",
            params!["ses_none", "h3", 0, "/w", Option::<String>::None],
        )
        .unwrap();
        c.execute(
            "insert into assignments values(?,?,?,?,?,?)",
            params!["u1", "box", "claude-code", "claude_1", "jobs", "2026-11-18T12:00:00"],
        )
        .unwrap();
        drop(c);

        assert_eq!(resumed_memory_from(&db, Some("ses_tutor"), None, None).as_deref(), Some("tutor"));
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_tutor"), None, None)),
            "tutor"
        );
        assert_eq!(
            starting_memory_with(Some("Jobs"), || resumed_memory_from(&db, Some("ses_tutor"), None, None)),
            "jobs"
        );
        assert_eq!(resumed_memory_from(&db, Some("ses_bad"), None, None), None);
        assert_eq!(resumed_memory_from(&db, Some("ses_none"), None, None), None);
        assert_eq!(
            resumed_memory_from(&db, Some("ses_none"), None, Some("claude_1")).as_deref(),
            Some("jobs")
        );
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_none"), None, None)),
            "main"
        );

        let c = Connection::open(&db).unwrap();
        c.execute(
            "insert into assignments values(?,?,?,?,?,?)",
            params!["u2", "box", "libri-core", "ses_tutor", "tutor", "2026-11-18T12:00:01"],
        )
        .unwrap();
        c.execute(
            "insert into assignments values(?,?,?,?,?,?)",
            params!["u3", "box", "libri-core", "ses_tutor", "main", "2026-11-18T12:00:02"],
        )
        .unwrap();
        drop(c);
        assert_eq!(resumed_memory_from(&db, Some("ses_tutor"), None, Some("claude_1")).as_deref(), Some("main"));
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_tutor"), None, Some("claude_1"))),
            "main"
        );

        assert_eq!(resumed_memory_from(&db, None, None, Some("claude_1")).as_deref(), Some("jobs"));
        let legacy_db = dir.join("legacy.db");
        let c = Connection::open(&legacy_db).unwrap();
        c.execute_batch(
            "create table assignments(uid text primary key, host text not null, harness text not null, session text not null, memory text not null, date text not null);
             create table core_sessions(id text primary key, handle text, ephemeral integer not null, cwd text not null);
             insert into core_sessions values('ses_old', 'h0', 0, '/w');",
        )
        .unwrap();
        drop(c);
        assert_eq!(resumed_memory_from(&legacy_db, Some("ses_old"), None, None), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolves_live_core_session_memory_before_core_sessions_row_exists() {
        use std::io::Read;
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("acta-mcp-core-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("c.sock");
        let db = dir.join("state.db");
        let serve_once = |socket: &std::path::Path, body: String| {
            let _ = std::fs::remove_file(socket);
            let listener = UnixListener::bind(socket).unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req = String::from_utf8_lossy(&raw).into_owned();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = stream.write_all(resp.as_bytes());
                req
            })
        };

        let core = crate::libri_core::Core::new(sock.clone(), "secret-tok".into());
        let body = r#"{"session":{"id":"ses_1","cwd":"/w","labels":{"memory":"tutor"}},"cursor":"0001"}"#.to_owned();

        let server = serve_once(&sock, body.clone());
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_1"), Some(&core), None)),
            "tutor"
        );
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /v1/sessions/ses_1 HTTP/1.1\r\n"));
        assert!(req.contains("Authorization: Bearer secret-tok\r\n"));

        let c = Connection::open(&db).unwrap();
        c.execute_batch(crate::ingest::STATE_SCHEMA).unwrap();
        drop(c);
        let server = serve_once(&sock, body);
        assert_eq!(resumed_memory_from(&db, Some("ses_1"), Some(&core), None).as_deref(), Some("tutor"));
        server.join().unwrap();

        let unreachable = crate::libri_core::Core::new(dir.join("missing.sock"), "secret-tok".into());
        let c = Connection::open(&db).unwrap();
        c.execute(
            "insert into core_sessions(id, handle, ephemeral, cwd, memory) values(?,?,?,?,?)",
            params!["ses_fb", "h1", 0, "/w", "jobs"],
        )
        .unwrap();
        drop(c);
        assert_eq!(
            resumed_memory_from(&db, Some("ses_fb"), Some(&unreachable), None).as_deref(),
            Some("jobs")
        );

        let c = Connection::open(&db).unwrap();
        c.execute(
            "insert into assignments values(?,?,?,?,?,?)",
            params!["u1", "box", "libri-core", "ses_1", "main", "2026-11-18T12:00:05"],
        )
        .unwrap();
        drop(c);
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_1"), Some(&unreachable), None)),
            "main"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memory_use_requires_create_for_unknown_memory() {
        let dir = std::env::temp_dir().join(format!("acta-mcp-memuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("memories")).unwrap();
        let _w = store::Writer::open_path(&dir.join("memories/main.db")).unwrap();
        let _w2 = store::Writer::open_path(&dir.join("memories/researcher.db")).unwrap();
        let prev = std::env::var_os("ACTA_HOME");
        // SAFETY: test runs in isolation for this key; restored before exit.
        unsafe { std::env::set_var("ACTA_HOME", &dir) };

        let mut mem = "main".to_owned();
        let err = call(&mut mem, "memory_use", &json!({"name": "scratch"})).unwrap_err();
        assert!(err.contains("does not exist"));
        assert!(err.contains("researcher"));
        assert_eq!(mem, "main");

        let ok_existing = call(&mut mem, "memory_use", &json!({"name": "researcher"})).unwrap();
        assert!(ok_existing.contains("existing"));
        assert_eq!(mem, "researcher");

        let ok_create = call(&mut mem, "memory_use", &json!({"name": "scratch", "create": true})).unwrap();
        assert!(ok_create.contains("new"));
        assert_eq!(mem, "scratch");

        let missing = call(&mut mem, "recent", &json!({"memory": "shop"})).unwrap();
        assert!(missing.contains("does not exist"));
        assert!(missing.contains("main"));

        match prev {
            Some(v) => unsafe { std::env::set_var("ACTA_HOME", v) },
            None => unsafe { std::env::remove_var("ACTA_HOME") },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_filters_translate_to_search_flags() {
        let mut args = vec!["hob".into(), "ptz".into()];
        push_typed_filters(
            &mut args,
            &json!({"from": "2026-12-01", "to": "2026-12-21", "kind": "user", "order": "new", "n": 8}),
        );
        assert_eq!(args, vec!["hob", "ptz", "--from", "2026-12-01", "--to", "2026-12-21", "--kind", "user", "--n", "8", "--new"]);
    }

    #[test]
    fn typed_filters_apply_to_every_multi_query_clause() {
        let args = recall_args(
            "street // alley --n 3 // neon street",
            &json!({"from": "2026-12-25", "kind": "user", "n": 15}),
        );
        assert_eq!(
            args,
            vec![
                "street", "--from", "2026-12-25", "--kind", "user", "--n", "15",
                "//",
                "alley", "--n", "3", "--from", "2026-12-25", "--kind", "user",
                "//",
                "neon", "street", "--from", "2026-12-25", "--kind", "user", "--n", "15",
            ]
        );
    }
}
