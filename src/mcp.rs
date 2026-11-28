//! `hippo2 mcp`: a stdio MCP server (newline-delimited JSON-RPC 2.0) with the
//! read-only tools and memory_use. Reads go straight to the memory's SQLite
//! file opened read-only: WAL lets readers run beside the daemon's writes, so
//! no socket protocol is needed. memory_use changes which memory this server
//! reads; the daemon sees the same call in the session log and files the
//! session's turns there from then on. HIPPO2_MEMORY names the memory a
//! session starts in, for a host that runs harnesses for a named memory.

use crate::search::{Memory, split_args};
use crate::store;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

pub const RULES: &str = "\
This server is the long-term memory: every past conversation kept word for word and searchable. Nothing in it is model-written.

Tools: recall WORDS first (best and latest matches, the user's own messages, matches in tool output, the days the subject came up). Use words the chat itself would use: names, ids, file names. In the query: 'exact phrase' in quotes, // OTHER WORDS for a second search in one call, --on 2026-10-09 for one day, --from X --to Y for a range (dates or message ids), --kind user for only the user's messages, --new or --old for strong matches newest or oldest first. open IDS shows messages whole with the message before and the three after; several in one call. around ID, timeline WORDS, day DATE, grep REGEX.

Memories: this session files to memory '{memory}' and reads from it until memory_use(name) is called; after that both its new turns and its reads use that memory. Call memory_use when the user names the memory to work in (for example tutor or jobs), and again whenever they switch. If turns went to the wrong memory, memory_move(from_id, to_id, memory) refiles them.

How to answer from memory:
1. If the recent thread holds the answer whole, answer with no tool call.
2. Otherwise recall once, then open the one to three messages the answer rests on in one call. State ids, names, numbers, dates and quotes only as read.
3. A spelling line means near spellings were searched: answer about the one the matches show. A renamed subject: give the current name and say it was renamed.
4. The latest word wins. Read the newest matches and what follows the opened message; keep planned, built, pushed, merged, deployed and verified apart.
5. A named time means search inside it and answer about that time.
6. If little turns up, try other words or a date range; if the chat does not support the premise, say so. Never guess.
7. Answer only what was asked, in one to three sentences; no message ids, no extra facts.";

fn tools() -> Value {
    let s = |props: Value, req: &[&str]| json!({"type": "object", "properties": props, "required": req});
    let mut list = json!([
        {"name": "recall", "description": "Search the whole conversation history. First move for anything not in the recent thread.",
         "inputSchema": s(json!({"query": {"type": "string", "description": "Words, 'exact phrases', options (--on DATE, --from X --to Y, --kind user, --new, --old), // for a second search"}}), &["query"])},
        {"name": "open", "description": "Messages whole, each with the message before and the three after.",
         "inputSchema": s(json!({"ids": {"type": "array", "items": {"type": "integer"}}, "at": {"type": "integer", "description": "character offset to continue a long message"}}), &["ids"])},
        {"name": "around", "description": "A one-line skim of the k messages either side of a message, tool traffic included.",
         "inputSchema": s(json!({"id": {"type": "integer"}, "k": {"type": "integer"}}), &["id"])},
        {"name": "timeline", "description": "Each day a subject came up, with that day's best match.",
         "inputSchema": s(json!({"query": {"type": "string"}}), &["query"])},
        {"name": "day", "description": "One day's conversation, one line a message.",
         "inputSchema": s(json!({"date": {"type": "string", "description": "YYYY-MM-DD"}, "page": {"type": "integer"}, "all": {"type": "boolean", "description": "include tool calls and output"}}), &["date"])},
        {"name": "grep", "description": "Messages matching a regular expression (case-insensitive), newest first.",
         "inputSchema": s(json!({"pattern": {"type": "string"}}), &["pattern"])},
        {"name": "memory_use", "description": "Switch this session to a named memory (main, tutor, jobs, ...): its turns are filed there and reads come from there until switched again. Created if new.",
         "inputSchema": s(json!({"name": {"type": "string", "description": "lower-case letters, digits, dashes"}}), &["name"])},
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

pub fn call(memory: &mut String, name: &str, a: &Value) -> Result<String, String> {
    if name == "memory_use" {
        let to = a["name"].as_str().unwrap_or("").trim().to_lowercase();
        if !store::valid_name(&to) {
            return Err(format!("'{to}' is not a memory name: lower-case letters, digits and dashes"));
        }
        *memory = to;
        let known = store::memories();
        let state = if known.contains(memory) { "existing" } else { "new; it is created when this session's next turn is filed" };
        return Ok(format!("This session now files to and reads from memory '{memory}' ({state}). Memories: {}", known.join(", ")));
    }
    if name == "memory_move" {
        return check_move(memory, a);
    }
    let c = match store::open_read(memory) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(format!("memory '{memory}' holds nothing yet")),
        Err(e) => return Err(e.to_string()),
    };
    let m = Memory { c: &c, spell: std::env::var("HIPPO2_OFF").map_or(true, |v| !v.split(',').any(|x| x == "spell")) };
    let q = |k: &str| split_args(a[k].as_str().unwrap_or(""));
    let r = match name {
        "recall" => m.recall(q("query")),
        "open" => m.open(&a["ids"].as_array().map(|v| v.iter().filter_map(Value::as_i64).collect::<Vec<_>>()).unwrap_or_default(), a["at"].as_u64().unwrap_or(0) as usize),
        "around" => m.around(a["id"].as_i64().unwrap_or(0), a["k"].as_u64().unwrap_or(5) as usize),
        "timeline" => m.timeline(q("query")),
        "day" => m.day(a["date"].as_str().unwrap_or(""), a["page"].as_u64().unwrap_or(1) as usize, a["all"].as_bool().unwrap_or(false)),
        "grep" => m.grep(vec![a["pattern"].as_str().unwrap_or("").to_owned()]),
        _ => return Err(format!("no such tool: {name}")),
    };
    r.map_err(|e| format!("{name} could not do that ({e})"))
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

/// The memory a host that runs the harness names for it (HIPPO2_MEMORY: Libri
/// sets it for a named memory's chat and workers), else the one a resumed or
/// labelled session belongs to, else main.
fn starting_memory() -> String {
    let named = std::env::var("HIPPO2_MEMORY").ok();
    starting_memory_with(named.as_deref(), resumed_memory)
}

pub fn serve() -> std::io::Result<()> {
    let mut memory = starting_memory();
    let stdin = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue }; // a notification
        let p = &req["params"];
        let reply = match req["method"].as_str().unwrap_or("") {
            "initialize" => json!({"result": {
                "protocolVersion": p["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "hippo2", "version": env!("CARGO_PKG_VERSION")},
                "instructions": RULES.replace("{memory}", &memory)}}),
            "ping" => json!({"result": {}}),
            "tools/list" => json!({"result": {"tools": tools()}}),
            "tools/call" => {
                let (text, err) = match call(&mut memory, p["name"].as_str().unwrap_or(""), &p["arguments"]) {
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
        let dir = std::env::temp_dir().join(format!("hippo2-test-mcp-{}", std::process::id()));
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

        // LIBRI_SESSION hits core_sessions.memory when no assignment exists.
        assert_eq!(resumed_memory_from(&db, Some("ses_tutor"), None, None).as_deref(), Some("tutor"));
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_tutor"), None, None)),
            "tutor"
        );
        // HIPPO2_MEMORY overrides LIBRI_SESSION.
        assert_eq!(
            starting_memory_with(Some("Jobs"), || resumed_memory_from(&db, Some("ses_tutor"), None, None)),
            "jobs"
        );
        // Invalid or null core_sessions.memory is ignored and falls back to CLAUDE_CODE_SESSION_ID or main.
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

        // An assignment for LIBRI_SESSION overrides core_sessions.memory.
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

        // CLAUDE_CODE_SESSION_ID alone still resolves from assignments.
        assert_eq!(resumed_memory_from(&db, None, None, Some("claude_1")).as_deref(), Some("jobs"));
        // Older state.db without core_sessions.memory fails over gracefully.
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

        let dir = std::env::temp_dir().join(format!("hippo2-mcp-core-{}", std::process::id()));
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

        // Even before state.db exists, live core GET /v1/sessions/{id} resolves labels.memory.
        let server = serve_once(&sock, body.clone());
        assert_eq!(
            starting_memory_with(None, || resumed_memory_from(&db, Some("ses_1"), Some(&core), None)),
            "tutor"
        );
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /v1/sessions/ses_1 HTTP/1.1\r\n"));
        assert!(req.contains("Authorization: Bearer secret-tok\r\n"));

        // With state.db present but no core_sessions row yet, live core still resolves labels.memory.
        let c = Connection::open(&db).unwrap();
        c.execute_batch(crate::ingest::STATE_SCHEMA).unwrap();
        drop(c);
        let server = serve_once(&sock, body);
        assert_eq!(resumed_memory_from(&db, Some("ses_1"), Some(&core), None).as_deref(), Some("tutor"));
        server.join().unwrap();

        // Unreachable core socket falls back to core_sessions.memory in state.db.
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

        // An existing assignment for LIBRI_SESSION takes precedence over the live core label.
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
}
