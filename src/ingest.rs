//! Incremental ingest. A log file is read from the byte offset reached last
//! time, and only complete lines are taken; a file that shrank or whose first
//! bytes changed was rewritten, and is read again from the start (the uid
//! check drops what is already stored). A harness that keeps its sessions in
//! SQLite is read past a cursor it chooses (OpenCode: the last update time),
//! and the Libri core's log past the cursor of its last event (libri_core.rs).
//!
//! Every message files to the memory its session is routed to: main until the
//! session calls memory_use, or, for a Libri core session with a `memory` label
//! or a session run in a folder the host routes to a memory
//! (HIPPO2_DIRECTORY_MEMORIES), that memory from its first message. Changing a
//! session's `memory` label after its first item is ignored; `memory_use` is
//! the way to switch.
//! A route is an assignment event like memory_use's, so a later memory_use
//! still switches the session, and a rescan files nothing back into main.
//! Offsets, cursors and memory assignments live in
//! state.db, committed after the memories, so a crash re-reads a few lines and
//! the uid check drops the repeats. Assignments and moves are append-only
//! events; a session's memory is its latest assignment.

use crate::store::{self, Message, Writer};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct Record {
    pub message: Message,
    /// Set when this record is the session's call to memory_use: the memory
    /// this message and everything after it in the session files to.
    pub route: Option<String>,
    /// Whether `route` may create a brand-new memory database.
    pub route_create: bool,
    /// Set when this record is the session's call to memory_move.
    pub moving: Option<Move>,
    /// The folder the session runs in, when its log says so.
    pub directory: Option<String>,
}

impl Record {
    pub fn new(message: Message) -> Record {
        Record { message, route: None, route_create: false, moving: None, directory: None }
    }
}

/// memory_move(from_id, to_id, memory): the messages of from_id's session
/// from from_id to to_id, in the memory the session reads, refiled to `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub from_id: i64,
    pub to_id: i64,
    pub to: String,
}

/// A harness that writes one JSON record per line.
pub trait Format {
    fn files(&self) -> Vec<PathBuf>;
    /// Before a file's new lines are read: its session id from the first line
    /// ("" when every line names its own), or None to leave the whole file
    /// out (a session recorded by another reader, or a subagent's).
    fn begin(&self, _path: &Path, _first: &[u8]) -> Option<String> {
        Some(String::new())
    }
    /// The folder a file's session runs in, when the file names it once near
    /// its start rather than on each record.
    fn directory(&self, _path: &Path, _first: &[u8]) -> Option<String> {
        None
    }
    /// One complete line, which starts `at` bytes into the file: a stable id
    /// for a log whose records carry none of their own.
    fn parse(&self, path: &Path, session: &str, at: u64, line: &[u8], out: &mut Vec<Record>);
}

/// A harness that keeps its sessions in SQLite or per-session archives.
pub trait Table {
    fn databases(&self) -> Vec<PathBuf>;
    /// When a path holds one session whose id is known from the path, name it
    /// so `Ingest` can skip Libri-owned sessions before reading or decompressing.
    fn session(&self, _db: &Path) -> Option<String> {
        None
    }
    /// The records added or completed past the cursor, and the new cursor.
    fn read(&self, db: &Path, cursor: i64, out: &mut Vec<Record>) -> rusqlite::Result<i64>;
}

pub enum Source {
    Lines(Box<dyn Format>),
    Table(Box<dyn Table>),
    Core(crate::libri_core::Core),
}

pub const DEFAULT_MEMORY: &str = "main";

/// Folders whose sessions file to a memory of their own, from
/// HIPPO2_DIRECTORY_MEMORIES: "FOLDER=MEMORY,...". A session in a folder below
/// one listed goes there too; the deepest listed folder wins.
pub fn directory_rules(spec: &str) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out = Vec::new();
    for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (dir, memory) = entry.rsplit_once('=').ok_or_else(|| format!("{entry}: expected FOLDER=MEMORY"))?;
        let dir = Path::new(dir.trim());
        let memory = memory.trim();
        if !dir.is_absolute() || !store::valid_name(memory) {
            return Err(format!("{entry}: the folder must be absolute and the memory a name of lower-case letters, digits and dashes"));
        }
        out.push((dir.to_path_buf(), memory.to_owned()));
    }
    Ok(out)
}

/// The memory the rules route a session in `dir` to, if any.
pub fn memory_for_directory<'a>(rules: &'a [(PathBuf, String)], dir: &str) -> Option<&'a str> {
    let dir = Path::new(dir);
    rules.iter().filter(|(d, _)| dir.starts_with(d)).max_by_key(|(d, _)| d.components().count()).map(|(_, m)| m.as_str())
}

/// A `"key":"value"` string field in the first 64 KB of a file: for logs
/// that name the session's folder in a header record near the start.
pub fn head_field(path: &Path, key: &str) -> Option<String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(1 << 16).read_to_end(&mut head).ok()?;
    let pat = format!("\"{key}\":\"");
    let at = head.windows(pat.len()).position(|w| w == pat.as_bytes())? + pat.len() - 1;
    // The value is a JSON string: read it as one, escapes and all.
    let mut de = serde_json::Deserializer::from_slice(&head[at..]).into_iter::<String>();
    de.next()?.ok()
}

/// The first bytes of a file kept to notice a rewrite.
const HEAD: usize = 512;

pub struct Ingest {
    state: Connection,
    files: HashMap<PathBuf, (u64, Vec<u8>)>,
    routes: HashMap<String, String>,
    /// Folders routed to memories (directory_rules).
    pub rules: Vec<(PathBuf, String)>,
    writers: HashMap<String, Writer>,
    host: String,
    /// Assignment events not yet committed to state.db.
    routed: Vec<[String; 6]>,
    moves: Vec<(String, String, String, Move, String)>,
    /// The last error each database gave, so a lasting one is logged once.
    errors: HashMap<PathBuf, String>,
    /// The harness sessions Libri runs: its own record holds their turns.
    pub libri: Option<crate::libri::Sessions>,
    /// The Libri core's sessions, by id, as their records last read.
    core: HashMap<String, crate::libri_core::Session>,
    /// Their harnesses' own ids: the core's log holds their turns, so the
    /// file readers leave them out.
    handles: HashSet<String>,
    /// Core sessions read and not yet committed to state.db.
    core_read: Vec<(String, crate::libri_core::Session)>,
    /// The cursor last committed for each core, by its socket.
    cursors: HashMap<PathBuf, String>,
}

#[derive(Default, Debug)]
pub struct Pass {
    pub files: usize,
    pub bytes: u64,
    pub messages: u64,
}

pub const STATE_SCHEMA: &str = "
pragma journal_mode=wal;
create table if not exists files(path text primary key, pos integer not null, head blob not null default x'');
create table if not exists assignments(uid text primary key, host text not null, harness text not null, session text not null, memory text not null, date text not null);
create table if not exists moves(uid text primary key, session text not null, source text not null, from_id integer not null, to_id integer not null, target text not null, date text not null, done integer not null default 0);
create table if not exists core_sessions(id text primary key, handle text, ephemeral integer not null, cwd text not null, memory text);
create table if not exists core_cursors(socket text primary key, cursor text not null);
";

fn load_routes(state: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    state
        .prepare("select session, memory from assignments order by date, rowid")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

fn load_core(state: &Connection) -> rusqlite::Result<HashMap<String, crate::libri_core::Session>> {
    state
        .prepare("select id, handle, ephemeral, cwd, memory from core_sessions")?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                crate::libri_core::Session {
                    handle: r.get(1)?,
                    ephemeral: r.get(2)?,
                    cwd: r.get(3)?,
                    memory: r.get(4)?,
                },
            ))
        })?
        .collect()
}

impl Ingest {
    pub fn open() -> rusqlite::Result<Ingest> {
        std::fs::create_dir_all(store::home()).ok();
        let state = Connection::open(store::home().join("state.db"))?;
        state.busy_timeout(std::time::Duration::from_secs(10))?;
        state.execute_batch(STATE_SCHEMA)?;
        let has_memory = state
            .prepare("pragma table_info(core_sessions)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "memory");
        if !has_memory {
            state.execute("alter table core_sessions add column memory text", [])?;
        }
        // As for the memories: in WAL mode a power cut loses at most the last
        // commits, which the next pass reads again. FULL would fsync once per file.
        state.execute_batch(
            "pragma synchronous=normal; pragma wal_autocheckpoint=4000; pragma journal_size_limit=16777216;",
        )?;
        let files = state
            .prepare("select path, pos, head from files")?
            .query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), (r.get::<_, i64>(1)? as u64, r.get(2)?))))?
            .collect::<Result<_, _>>()?;
        let routes = load_routes(&state)?;
        let rules = directory_rules(&std::env::var("HIPPO2_DIRECTORY_MEMORIES").unwrap_or_default())
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(format!("HIPPO2_DIRECTORY_MEMORIES: {e}").into()))?;
        let core = load_core(&state)?;
        let handles = core.values().filter_map(|s| s.handle.clone()).collect();
        let cursors = state
            .prepare("select socket, cursor from core_cursors")?
            .query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(Ingest {
            state,
            files,
            routes,
            rules,
            writers: HashMap::new(),
            host: store::host(),
            routed: vec![],
            moves: vec![],
            errors: HashMap::new(),
            libri: crate::libri::state().map(|s| crate::libri::Sessions::new(&s)),
            core,
            handles,
            core_read: vec![],
            cursors,
        })
    }

    pub fn writer(&mut self, name: &str) -> rusqlite::Result<&mut Writer> {
        if !self.writers.contains_key(name) {
            self.writers.insert(name.to_owned(), Writer::open(name)?);
        }
        Ok(self.writers.get_mut(name).unwrap())
    }

    pub fn memory_of(&self, session: &str) -> String {
        self.routes.get(session).cloned().unwrap_or_else(|| DEFAULT_MEMORY.to_owned())
    }

    /// File one record: note a route or a move it carries, then store it in
    /// its session's memory. Returns whether the message was new.
    pub fn file(&mut self, r: Record) -> rusqlite::Result<bool> {
        if r.message.harness != "libri" && self.libri.as_ref().is_some_and(|l| l.holds(&r.message.session)) {
            return Ok(false);
        }
        if r.message.harness != crate::libri_core::HARNESS && self.handles.contains(&r.message.session) {
            return Ok(false);
        }
        let session = r.message.session.clone();
        // A session not yet routed that runs in a routed folder goes to that folder's memory.
        let explicit = r.route.filter(|n| {
            store::valid_name(n)
                && (r.route_create
                    || n == DEFAULT_MEMORY
                    || self.writers.contains_key(n)
                    || store::memory_path(n).exists())
        });
        let route = explicit.or_else(|| {
            if self.routes.contains_key(&session) {
                return None;
            }
            memory_for_directory(&self.rules, r.directory.as_deref()?).map(str::to_owned)
        });
        // An assignment is recorded only when it changes the session's memory.
        if let Some(to) = route.filter(|n| self.routes.get(&session) != Some(n)) {
            self.routes.insert(session.clone(), to.clone());
            let m = &r.message;
            self.routed.push([store::global_uid(&self.host, m), self.host.clone(), m.harness.to_owned(), session.clone(), to, m.date.clone()]);
        }
        let memory = self.memory_of(&session);
        if let Some(mv) = r.moving.filter(|mv| store::valid_name(&mv.to)) {
            self.moves.push((store::global_uid(&self.host, &r.message), session, memory.clone(), mv, r.message.date.clone()));
        }
        let host = self.host.clone();
        self.writer(&memory)?.add(&host, &r.message)
    }

    /// Commit the memories, then the events and any file positions reached.
    fn commit_positions(&mut self, positions: &[(PathBuf, u64, Vec<u8>)]) -> rusqlite::Result<()> {
        self.commit_at(positions, None)
    }

    /// Commit the memories, then the state: updated file positions or a core's
    /// cursor with what else was read.
    fn commit_at(&mut self, positions: &[(PathBuf, u64, Vec<u8>)], cursor: Option<(&Path, &str)>) -> rusqlite::Result<()> {
        for w in self.writers.values_mut() {
            w.commit()?;
        }
        let tx = self.state.transaction()?;
        for (path, pos, head) in positions {
            tx.execute("insert or replace into files values(?,?,?)", params![path.to_string_lossy(), *pos as i64, head])?;
        }
        if let Some((socket, cursor)) = cursor {
            tx.execute("insert or replace into core_cursors values(?,?)", params![socket.to_string_lossy(), cursor])?;
        }
        for a in self.routed.drain(..) {
            tx.execute("insert or ignore into assignments values(?,?,?,?,?,?)", rusqlite::params_from_iter(a))?;
        }
        for (uid, session, source, mv, date) in self.moves.drain(..) {
            tx.execute(
                "insert or ignore into moves(uid, session, source, from_id, to_id, target, date) values(?,?,?,?,?,?,?)",
                params![uid, session, source, mv.from_id, mv.to_id, mv.to, date],
            )?;
        }
        for (id, s) in self.core_read.drain(..) {
            tx.execute(
                "insert or replace into core_sessions(id, handle, ephemeral, cwd, memory) values(?,?,?,?,?)",
                params![id, s.handle, s.ephemeral, s.cwd, s.memory],
            )?;
        }
        tx.commit()?;
        self.apply_moves()
    }

    /// Roll back any open write transactions across all cached memory writers.
    fn rollback_writers(&mut self) {
        for w in self.writers.values_mut() {
            let _ = w.rollback();
        }
    }

    /// Roll back uncommitted writer transactions and revert dirty in-memory
    /// routing and session state back to what is committed in state.db.
    fn rollback_batch(&mut self) {
        self.rollback_writers();
        self.routed.clear();
        self.moves.clear();
        self.core_read.clear();
        if let Ok(routes) = load_routes(&self.state) {
            self.routes = routes;
        }
        if let Ok(core) = load_core(&self.state) {
            self.handles = core.values().filter_map(|s| s.handle.clone()).collect();
            self.core = core;
        }
    }

    /// Carry out the moves not yet done. A move copies the range into the
    /// target memory and marks it moved out of the source; neither memory's
    /// message rows are changed or deleted.
    fn apply_moves(&mut self) -> rusqlite::Result<()> {
        let pending: Vec<(String, String, String, i64, i64, String)> = self
            .state
            .prepare("select uid, session, source, from_id, to_id, target from moves where done=0 order by date, rowid")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<Result<_, _>>()?;
        for (uid, _session, source, a, b, target) in pending {
            if source != target {
                let rows = self.writer(&source)?.range(a, b)?;
                if rows.is_empty() {
                    if self.writer(&source)?.max_id()? < a.max(b) {
                        continue;
                    }
                } else {
                    self.writer(&target)?.take_in(&rows)?;
                    self.writer(&target)?.commit()?;
                    self.writer(&source)?.mark_moved(&rows, &target)?;
                    self.writer(&source)?.commit()?;
                }
            }
            self.state.execute("update moves set done=1 where uid=?", [uid])?;
        }
        Ok(())
    }

    pub fn pass(&mut self, source: &Source) -> rusqlite::Result<Pass> {
        if let Some(l) = &mut self.libri {
            l.refresh();
        }
        let res = match source {
            Source::Lines(f) => self.pass_lines(f.as_ref()),
            Source::Table(t) => self.pass_table(t.as_ref()),
            Source::Core(c) => self.pass_core(c),
        };
        if res.is_err() {
            self.rollback_batch();
        }
        res
    }

    /// Take in what the Libri core's log has gained, a page at a time: the
    /// memories first, then the cursor and the session records.
    fn pass_core(&mut self, core: &crate::libri_core::Core) -> rusqlite::Result<Pass> {
        use crate::libri_core::Event;
        let mut done = Pass::default();
        let key = core.socket.clone();
        loop {
            let events = match core.read(self.cursors.get(&key).map(String::as_str)) {
                Ok(events) => {
                    self.errors.remove(&key);
                    events
                }
                // The daemon is away or restarting: the next pass reads on from the same cursor.
                Err(e) => {
                    self.failed(&key, e);
                    return Ok(done);
                }
            };
            let Some(last) = events.last().map(|(cursor, _)| cursor.clone()) else { return Ok(done) };
            let full = events.len() >= crate::libri_core::PAGE;
            // Validate every item's session before mutating writers or in-memory
            // state so stopping on an unknown session never leaves partial writes
            // or uncommitted SQLite transactions behind.
            let mut seen_sessions = HashSet::new();
            for (_, event) in &events {
                match event {
                    Some(Event::Session(id, _)) => {
                        seen_sessions.insert(id.as_str());
                    }
                    Some(Event::Item { session, .. })
                        if !self.core.contains_key(session) && !seen_sessions.contains(session.as_str()) =>
                    {
                        self.failed(&key, format!("an item of {session}, whose record the log never gave: reading stops here"));
                        return Ok(done);
                    }
                    _ => {}
                }
            }
            let mut records = Vec::new();
            for (_, event) in events {
                match event {
                    Some(Event::Session(id, session)) => self.core_session(id, session),
                    Some(Event::Item { session, date, item }) => {
                        let Some(known) = self.core.get(&session).cloned() else {
                            self.rollback_batch();
                            self.failed(&key, format!("an item of {session}, whose record the log never gave: reading stops here"));
                            return Ok(done);
                        };
                        if known.ephemeral {
                            continue;
                        }
                        crate::libri_core::records(&session, &date, &item, &mut records);
                        for mut r in records.drain(..) {
                            r.directory = Some(known.cwd.clone());
                            if !r.route.as_deref().is_some_and(store::valid_name)
                                && !self.routes.contains_key(&session)
                                && known.memory.is_some()
                            {
                                r.route = known.memory.clone();
                                r.route_create = true;
                            }
                            if self.file(r)? {
                                done.messages += 1;
                            }
                        }
                    }
                    // Not in the core yet: it keeps every event. Said each time,
                    // as each gap loses something of its own.
                    Some(Event::Gap(gap)) => eprintln!("{}: the core's log passed over events it no longer keeps, which are not in memory: {gap}", key.display()),
                    None => {}
                }
            }
            done.files = 1;
            self.commit_at(&[], Some((&key, &last)))?;
            self.cursors.insert(key.clone(), last);
            if !full {
                return Ok(done);
            }
        }
    }

    fn core_session(&mut self, id: String, session: crate::libri_core::Session) {
        if self.core.get(&id) == Some(&session) {
            return;
        }
        if let Some(handle) = &session.handle {
            self.handles.insert(handle.clone());
        }
        self.core.insert(id.clone(), session.clone());
        self.core_read.push((id, session));
    }

    /// A source's failure, logged once while it lasts.
    fn failed(&mut self, key: &Path, e: String) {
        if self.errors.get(key) != Some(&e) {
            eprintln!("{}: {e}", key.display());
            self.errors.insert(key.to_path_buf(), e);
        }
    }

    /// Take in whatever the log files have gained since the last pass.
    fn pass_lines(&mut self, format: &dyn Format) -> rusqlite::Result<Pass> {
        const FLUSH_MESSAGES: u64 = 500;
        let mut done = Pass::default();
        let mut records = Vec::new();
        let mut pending: Vec<(PathBuf, u64, Vec<u8>)> = Vec::new();
        let mut pending_msgs: u64 = 0;
        for path in format.files() {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let size = meta.len();
            let (mut pos, head) = self.files.get(&path).cloned().unwrap_or_default();
            if size == pos {
                continue;
            }
            let Ok(file) = std::fs::File::open(&path) else { continue };
            let mut reader = BufReader::with_capacity(1 << 20, file);
            let mut first = Vec::new();
            if reader.read_until(b'\n', &mut first).is_err() || first.last() != Some(&b'\n') {
                continue; // the first line is still being written
            }
            let now = first[..first.len().min(HEAD)].to_vec();
            if size < pos || (!head.is_empty() && now != head) {
                pos = 0; // rewritten: read again; known messages are skipped by uid
            }
            let start = pos;
            match format.begin(&path, &first) {
                None => pos = size, // left out: remember the size so it is not looked at again until it grows
                Some(session)
                    if !session.is_empty()
                        && (self.handles.contains(&session) || self.libri.as_ref().is_some_and(|l| l.holds(&session))) =>
                {
                    pos = size; // already recorded by Libri or Libri core
                }
                Some(session) => {
                    let directory = format.directory(&path, &first);
                    let mut line = Vec::new();
                    if pos == 0 {
                        line = std::mem::take(&mut first);
                    } else if reader.seek(SeekFrom::Start(pos)).is_err() || reader.read_until(b'\n', &mut line).is_err() {
                        continue;
                    }
                    while line.last() == Some(&b'\n') {
                        let at = pos;
                        pos += line.len() as u64;
                        records.clear();
                        format.parse(&path, &session, at, &line, &mut records);
                        for mut r in records.drain(..) {
                            if r.directory.is_none() {
                                r.directory.clone_from(&directory);
                            }
                            if self.file(r)? {
                                done.messages += 1;
                                pending_msgs += 1;
                            }
                        }
                        line.clear();
                        if reader.read_until(b'\n', &mut line).is_err() {
                            break;
                        }
                    }
                }
            }
            if pos != start || now != head {
                pending.push((path, pos, now));
                done.files += 1;
                done.bytes += pos.saturating_sub(start);
                if pending_msgs >= FLUSH_MESSAGES {
                    self.commit_positions(&pending)?;
                    for (p, pos, head) in pending.drain(..) {
                        self.files.insert(p, (pos, head));
                    }
                    pending_msgs = 0;
                }
            }
        }
        if !pending.is_empty() {
            self.commit_positions(&pending)?;
            for (p, pos, head) in pending {
                self.files.insert(p, (pos, head));
            }
        }
        Ok(done)
    }

    fn pass_table(&mut self, table: &dyn Table) -> rusqlite::Result<Pass> {
        const FLUSH_MESSAGES: u64 = 500;
        let mut done = Pass::default();
        let mut pending: Vec<(PathBuf, u64, Vec<u8>)> = Vec::new();
        let mut pending_msgs: u64 = 0;
        for db in table.databases() {
            if let Some(session) = table.session(&db)
                && (self.handles.contains(&session) || self.libri.as_ref().is_some_and(|l| l.holds(&session)))
            {
                continue;
            }
            let cursor = self.files.get(&db).map_or(0, |f| f.0 as i64);
            let mut records = Vec::new();
            let next = match table.read(&db, cursor, &mut records) {
                Ok(n) => {
                    self.errors.remove(&db);
                    n
                }
                // Another program owns the file; a busy moment passes, a lasting fault is logged once.
                Err(e) => {
                    self.failed(&db, e.to_string());
                    continue;
                }
            };
            for r in records {
                if self.file(r)? {
                    done.messages += 1;
                    pending_msgs += 1;
                }
            }
            if next != cursor {
                pending.push((db, next as u64, vec![]));
                done.files += 1;
                if pending_msgs >= FLUSH_MESSAGES {
                    self.commit_positions(&pending)?;
                    for (p, pos, head) in pending.drain(..) {
                        self.files.insert(p, (pos, head));
                    }
                    pending_msgs = 0;
                }
            }
        }
        if !pending.is_empty() {
            self.commit_positions(&pending)?;
            for (p, pos, head) in pending {
                self.files.insert(p, (pos, head));
            }
        }
        Ok(done)
    }

    /// Commit what `file` took in outside a pass (the backfill).
    pub fn finish(&mut self) -> rusqlite::Result<()> {
        let res = self.commit_positions(&[]);
        if res.is_err() {
            self.rollback_batch();
        }
        res
    }
}

/// What a tool call means to hippo2, by its name in any harness's log
/// (memory_use, mcp__hippo2__memory_use, hippo2_memory_use, ...): the memory a
/// memory_use call routes its session to, or the move a memory_move call asks
/// for. Arguments may come as an object or as a JSON string.
pub fn tool_effect(name: &str, args: &serde_json::Value) -> (Option<String>, Option<Move>) {
    let parsed;
    let args = match args.as_str() {
        Some(s) => {
            parsed = serde_json::from_str(s).unwrap_or_default();
            &parsed
        }
        None => args,
    };
    let is = |tool: &str| name == tool || b"_./:-".iter().any(|&c| name.len() > tool.len() && name.ends_with(tool) && name.as_bytes()[name.len() - tool.len() - 1] == c);
    if is("memory_use") {
        return (args["name"].as_str().map(|n| n.trim().to_lowercase()), None);
    }
    if is("memory_move") {
        let (Some(from_id), Some(to_id), Some(to)) = (args["from_id"].as_i64(), args["to_id"].as_i64(), args["memory"].as_str()) else {
            return (None, None);
        };
        return (None, Some(Move { from_id, to_id, to: to.trim().to_lowercase() }));
    }
    (None, None)
}

/// A tool call as a record: "name {arguments}", with what it means to hippo2.
pub fn tool_record(message: Message, name: &str, args: &serde_json::Value) -> Record {
    let parsed;
    let obj = match args.as_str() {
        Some(s) => {
            parsed = serde_json::from_str(s).unwrap_or_default();
            &parsed
        }
        None => args,
    };
    let (route, moving) = tool_effect(name, obj);
    let route_create = obj["create"].as_bool().unwrap_or(false);
    Record { message, route, route_create, moving, directory: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_memory_tools_by_name_in_any_harness() {
        assert_eq!(tool_effect("mcp__hippo2__memory_use", &json!({"name": "Tutor"})).0.as_deref(), Some("tutor"));
        assert_eq!(tool_effect("hippo2_memory_use", &json!("{\"name\":\"jobs\"}")).0.as_deref(), Some("jobs"));
        assert_eq!(tool_effect("not_memory_user", &json!({"name": "x"})).0, None);
        assert_eq!(tool_effect("xmemory_use", &json!({"name": "x"})).0, None);
        let mv = tool_effect("memory_move", &json!({"from_id": 4, "to_id": 9, "memory": "tutor"})).1;
        assert_eq!(mv, Some(Move { from_id: 4, to_id: 9, to: "tutor".into() }));
    }

    #[test]
    fn routes_folders_by_the_deepest_listed_parent() {
        let rules = directory_rules(" /home/b/ark/hippo-climb=trial, /tmp=trial ,/home/b/ark/hippo-climb/keep=main").unwrap();
        assert_eq!(memory_for_directory(&rules, "/home/b/ark/hippo-climb"), Some("trial"));
        assert_eq!(memory_for_directory(&rules, "/home/b/ark/hippo-climb/r2/opus/tmp"), Some("trial"));
        assert_eq!(memory_for_directory(&rules, "/tmp/musetest"), Some("trial"));
        assert_eq!(memory_for_directory(&rules, "/home/b/ark/hippo-climb/keep/x"), Some("main"));
        // Whole folder names only.
        assert_eq!(memory_for_directory(&rules, "/tmpfiles"), None);
        assert_eq!(memory_for_directory(&rules, "/home/b/ark/hippo-climb2"), None);
        assert_eq!(memory_for_directory(&rules, "/home/b/ark/hippo2"), None);
        assert!(directory_rules("").unwrap().is_empty());
        assert!(directory_rules("tmp=trial").is_err());
        assert!(directory_rules("/tmp=Trial").is_err());
        assert!(directory_rules("/tmp").is_err());
    }

    #[test]
    fn reads_a_header_field_near_the_start_of_a_file() {
        let dir = std::env::temp_dir().join(format!("hippo2-test-head-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.jsonl");
        std::fs::write(&f, "{\"type\":\"title\",\"title\":\"says \\\"cwd\\\":\\\"/no\\\"\"}\n{\"type\":\"session\",\"cwd\":\"/home/b/a \\\"q\\\"\"}\n").unwrap();
        assert_eq!(head_field(&f, "cwd").as_deref(), Some("/home/b/a \"q\""));
        assert_eq!(head_field(&f, "workspace_root"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A stable id for a log line that carries none of its own: FNV-1a over its
/// bytes. Log files are append-only, so a line's bytes never change.
pub fn line_id(line: &[u8]) -> String {
    let h = line.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

/// A folder under the home directory, or the path an environment variable names.
pub fn home_dir(var: &str, rel: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rel))
}

/// Every file named by `keep` under `root`, `depth` folders down.
pub fn files_at(root: &Path, depth: usize, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut level = vec![root.to_path_buf()];
    for _ in 0..depth {
        level = level.iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path())).filter(|p| p.is_dir()).collect();
    }
    level.iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path())).filter(|p| keep(p)).collect()
}

/// Text blocks of a content array joined, or a string as it is.
pub fn text_of(v: &serde_json::Value, key: &str) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts.iter().filter_map(|p| p[key].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Ingest, rescans, the backfill and moves against a real store. One test,
/// since the store's location is process-wide (HIPPO2_HOME).
#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::claude::ClaudeCode;
    use std::io::Write;

    fn line(uuid: &str, kind: &str, date: &str, content: &str) -> String {
        format!(r#"{{"type":"{kind}","uuid":"{uuid}","sessionId":"s1","timestamp":"{date}","message":{{"content":{content}}}}}"#) + "\n"
    }

    fn rows(memory: &str) -> Vec<(i64, String)> {
        let c = store::open_read(memory).unwrap().unwrap();
        c.prepare("select i, text from m order by i").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn ingests_rescans_backfills_and_moves() {
        let dir = std::env::temp_dir().join(format!("hippo2-test-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("projects/p/s1.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        // SAFETY: the only test that reads HIPPO2_HOME.
        unsafe { std::env::set_var("HIPPO2_HOME", dir.join("home")) };
        let src = Source::Lines(Box::new(ClaudeCode { root: dir.join("projects") }));
        let mut ing = Ingest::open().unwrap();

        let mut text = line("u1", "user", "2026-11-12T13:00:00.000Z", r#""first question""#) + &line("u2", "assistant", "2026-11-12T13:00:05.000Z", r#"[{"type":"text","text":"first answer"}]"#);
        std::fs::write(&log, &text).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 2);
        // A line still being written waits; once whole it is taken.
        let third = line("u3", "user", "2026-11-12T13:01:00.000Z", r#""second question""#);
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(&third.as_bytes()[..20]).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 0);
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(&third.as_bytes()[20..]).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 1);
        text += &third;

        // Rewritten with a new head and the same length: read again, nothing doubled, the new line kept.
        let rewritten = line("u0", "user", "2026-11-12T12:59:00.000Z", r#""zeroth question""#) + &text;
        std::fs::write(&log, rewritten.as_bytes()).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 1);
        // Shrunk: read again from the start, nothing new.
        std::fs::write(&log, &text).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 0);
        assert_eq!(rows("main").len(), 4);

        // The backfill: a live session is left alone, a repeat and an off-record session are skipped, a rerun adds nothing.
        let old = dir.join("old");
        std::fs::create_dir_all(old.join("main")).unwrap();
        let rec = |i: i64, s: &str, text: &str| format!(r#"{{"i":{i},"kind":"user","text":"{text}","date":"2026-07-14T08:59:14-04:00","src":{{"h":"claude","s":"{s}"}}}}"#);
        let day = [rec(1, "s1", "first question"), rec(2, "gone", "launch the ship"), rec(3, "gone", "launch the ship"), rec(4, "secret", "x"), rec(5, "gone", "status?")].join("\n");
        std::fs::write(old.join("main/2026-07-14.jsonl"), day).unwrap();
        std::fs::write(old.join("offrecord.jsonl"), r##"{"harness":"claude","session":"secret","marker":"#offrecord"}"##).unwrap();
        let r = crate::backfill::run(&mut ing, &old).unwrap();
        assert_eq!((r.read, r.added, r.live_sessions, r.duplicates, r.off_record), (5, 2, 1, 1, 1));
        assert_eq!(crate::backfill::run(&mut ing, &old).unwrap().added, 0);
        assert_eq!(rows("main").len(), 6);

        // memory_move: the first two messages of s1 go to tutor and leave main's view.
        let ids: Vec<i64> = rows("main").iter().filter(|r| r.1.starts_with("first")).map(|r| r.0).collect();
        let call = |uuid: &str, name: &str, input: &str| line(uuid, "assistant", "2026-11-12T13:02:00.000Z", &format!(r#"[{{"type":"tool_use","name":"{name}","input":{input}}}]"#));
        let mv = call("u4", "mcp__hippo2__memory_move", &format!(r#"{{"from_id":{},"to_id":{},"memory":"tutor"}}"#, ids[0], ids[1]));
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(mv.as_bytes()).unwrap();
        ing.pass(&src).unwrap();
        assert!(rows("main").iter().all(|r| !r.1.starts_with("first")));
        let tutor = rows("tutor");
        assert_eq!(tutor.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["first question", "first answer"]);
        // Switched to tutor, the session moves them back: main shows them again.
        let back = call("u5", "mcp__hippo2__memory_use", r#"{"name":"tutor"}"#)
            + &call("u6", "mcp__hippo2__memory_move", &format!(r#"{{"from_id":{},"to_id":{},"memory":"main"}}"#, tutor[0].0, tutor[1].0));
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(back.as_bytes()).unwrap();
        ing.pass(&src).unwrap();
        assert_eq!(rows("main").iter().filter(|r| r.1.starts_with("first")).count(), 2);
        assert!(rows("tutor").iter().all(|r| !r.1.starts_with("first")));

        // A session run in a routed folder files to that folder's memory from its first message.
        let in_dir = |uuid: &str, kind: &str, cwd: &str, content: &str| {
            format!(r#"{{"type":"{kind}","uuid":"{uuid}","sessionId":"g1","cwd":"{cwd}","timestamp":"2026-11-11T16:38:00.000Z","message":{{"content":{content}}}}}"#) + "\n"
        };
        ing.rules = directory_rules("/home/b/ark/hippo-climb=trial,/tmp=trial").unwrap();
        let main_before = rows("main").len();
        let grader = dir.join("projects/-tmp/g1.jsonl");
        std::fs::create_dir_all(grader.parent().unwrap()).unwrap();
        let mut g = in_dir("g1", "user", "/tmp", r#""You grade answers from an AI assistant's memory test.""#)
            + &in_dir("g2", "assistant", "/tmp", r#"[{"type":"text","text":"{\"score\": 0.5}"}]"#);
        std::fs::write(&grader, &g).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 2);
        assert_eq!(rows("trial").len(), 2);
        assert_eq!(rows("main").len(), main_before);
        // Its assignment is kept: reopened with no folder rules, and the log rewritten, it still files to trial.
        drop(ing);
        let mut ing = Ingest::open().unwrap();
        assert!(ing.rules.is_empty());
        g = in_dir("g0", "user", "/tmp", r#""grade this one too""#) + &g;
        std::fs::write(&grader, &g).unwrap();
        assert_eq!(ing.pass(&src).unwrap().messages, 1);
        assert_eq!((rows("trial").len(), rows("main").len()), (3, main_before));
        // The backfill finds a routed session's live log in its own memory and leaves it alone.
        let old2 = dir.join("old2");
        std::fs::create_dir_all(old2.join("main")).unwrap();
        std::fs::write(old2.join("main/2026-11-11.jsonl"), rec(9, "g1", "grade this one too")).unwrap();
        let main_now = rows("main").len();
        let r = crate::backfill::run(&mut ing, &old2).unwrap();
        assert_eq!((r.read, r.added, r.live_sessions), (1, 0, 1));
        assert_eq!(rows("main").len(), main_now);
        // memory_use still switches the session.
        ing.rules = directory_rules("/tmp=trial").unwrap();
        g += &in_dir("g3", "assistant", "/tmp", r#"[{"type":"tool_use","name":"mcp__hippo2__memory_use","input":{"name":"main"}}]"#);
        g += &in_dir("g4", "user", "/tmp", r#""back in main""#);
        std::fs::write(&grader, &g).unwrap();
        ing.pass(&src).unwrap();
        assert_eq!(rows("main").last().unwrap().1, "back in main");
        assert_eq!(rows("trial").len(), 3);

        // A session Libri keeps for a chat is left out: Libri's own record holds its turns.
        std::fs::create_dir_all(dir.join("libri/sessions")).unwrap();
        std::fs::write(dir.join("libri/sessions/main.json"), r#"{"claude":"k1","last":"claude"}"#).unwrap();
        ing.libri = Some(crate::libri::Sessions::new(&dir.join("libri")));
        let kept = dir.join("projects/p/k1.jsonl");
        let k = |uuid: &str| format!(r#"{{"type":"user","uuid":"{uuid}","sessionId":"k1","timestamp":"2026-11-12T13:05:00.000Z","message":{{"content":"a Libri turn"}}}}"#) + "\n";
        std::fs::write(&kept, k("k-a")).unwrap();
        let main_now = rows("main").len();
        assert_eq!(ing.pass(&src).unwrap().messages, 0);
        assert_eq!(rows("main").len(), main_now);

        // A libri-core session with labels.memory files into that memory from turn 1
        // (taking precedence over directory rules), preserves the assignment across
        // reopen, lets memory_use switch it later, and picks up labels.memory added by
        // session.updated before the first turn.
        let serve_core = |socket: &Path, body: String| {
            let _ = std::fs::remove_file(socket);
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = stream.write_all(resp.as_bytes());
            })
        };
        let core_sock = dir.join("c.sock");
        let core_src = Source::Core(crate::libri_core::Core::new(core_sock.clone(), "tok".into()));
        ing.rules = directory_rules("/tmp=trial").unwrap();
        let tutor_before = rows("tutor").len();
        let trial_before = rows("trial").len();
        let main_before = rows("main").len();
        let page1 = [
            r#"{"cursor":"1","at":"2026-11-18T12:00:00.000Z","session":"ses_t","type":"session.created","record":{"id":"ses_t","cwd":"/tmp","handle":"h_t","ephemeral":false,"labels":{"memory":"tutor"}}}"#,
            r#"{"cursor":"2","at":"2026-11-18T12:00:01.000Z","session":"ses_t","type":"item.completed","item":{"id":"itm_t1","kind":"message","role":"user","text":"first tutor turn","origin":{"kind":"owner"}}}"#,
            r#"{"cursor":"3","at":"2026-11-18T12:00:02.000Z","session":"ses_u","type":"session.created","record":{"id":"ses_u","cwd":"/tmp","handle":"h_u","ephemeral":false}}"#,
            r#"{"cursor":"4","at":"2026-11-18T12:00:03.000Z","session":"ses_u","type":"session.updated","record":{"id":"ses_u","cwd":"/tmp","handle":"h_u","ephemeral":false,"labels":{"memory":"jobs"}}}"#,
            r#"{"cursor":"5","at":"2026-11-18T12:00:04.000Z","session":"ses_u","type":"item.completed","item":{"id":"itm_u1","kind":"message","role":"user","text":"first jobs turn","origin":{"kind":"owner"}}}"#,
        ]
        .join("\n")
            + "\n";
        let server = serve_core(&core_sock, page1);
        assert_eq!(ing.pass(&core_src).unwrap().messages, 2);
        server.join().unwrap();
        assert_eq!(rows("tutor").len(), tutor_before + 1);
        assert_eq!(rows("tutor").last().unwrap().1, "first tutor turn");
        assert_eq!(rows("jobs").iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["first jobs turn"]);
        assert_eq!(rows("trial").len(), trial_before);
        assert_eq!(rows("main").len(), main_before);

        // Across reopen, ses_t stays in tutor, and memory_use("main") switches it cleanly.
        drop(ing);
        let mut ing = Ingest::open().unwrap();
        assert_eq!(ing.core["ses_t"].memory.as_deref(), Some("tutor"));
        assert_eq!(ing.core["ses_u"].memory.as_deref(), Some("jobs"));
        let page2 = [
            r#"{"cursor":"6","at":"2026-11-18T12:00:05.000Z","session":"ses_t","type":"item.completed","item":{"id":"itm_t2","kind":"message","role":"user","text":"second tutor turn","origin":{"kind":"owner"}}}"#,
            r#"{"cursor":"7","at":"2026-11-18T12:00:06.000Z","session":"ses_t","type":"item.completed","item":{"id":"itm_t3","kind":"tool_call","name":"mcp__hippo2__memory_use","input":{"name":"main"},"output":"ok","status":"completed"}}"#,
            r#"{"cursor":"8","at":"2026-11-18T12:00:07.000Z","session":"ses_t","type":"item.completed","item":{"id":"itm_t4","kind":"message","role":"user","text":"now in main","origin":{"kind":"owner"}}}"#,
        ]
        .join("\n")
            + "\n";
        let server = serve_core(&core_sock, page2);
        assert_eq!(ing.pass(&core_src).unwrap().messages, 4);
        server.join().unwrap();
        assert_eq!(rows("tutor").len(), tutor_before + 2);
        assert_eq!(rows("tutor").last().unwrap().1, "second tutor turn");
        assert_eq!(rows("main").last().unwrap().1, "now in main");

        // A page containing a valid event followed by an unknown-session item stops
        // cleanly without partial writes, leaked state, or an uncommitted transaction.
        let main_before_bad = rows("main").len();
        let bad_page = [
            r#"{"cursor":"9","at":"2026-11-18T12:00:08.000Z","session":"ses_t","type":"item.completed","item":{"id":"itm_t5","kind":"message","role":"user","text":"must not leak","origin":{"kind":"owner"}}}"#,
            r#"{"cursor":"10","at":"2026-11-18T12:00:09.000Z","session":"ses_missing","type":"item.completed","item":{"id":"itm_m1","kind":"message","role":"user","text":"unknown session","origin":{"kind":"owner"}}}"#,
        ]
        .join("\n")
            + "\n";
        let server = serve_core(&core_sock, bad_page);
        let pass = ing.pass(&core_src).unwrap();
        server.join().unwrap();
        assert_eq!((pass.files, pass.messages), (0, 0));
        assert_eq!(ing.cursors.get(&core_sock).map(String::as_str), Some("8"));
        assert!(ing.routed.is_empty());
        assert!(ing.moves.is_empty());
        assert!(ing.core_read.is_empty());
        // Committing writers afterwards must not publish the aborted page's item.
        ing.finish().unwrap();
        assert_eq!(rows("main").len(), main_before_bad);

        // Scoped transactions: no writer holds an open transaction while idle,
        // and Writer::rollback discards uncommitted rows while keeping the writer usable.
        assert!(ing.writers.values().all(|w| !w.in_tx()));
        ing.writer("main")
            .unwrap()
            .add(
                "h",
                &Message {
                    uid: "rb-1".into(),
                    harness: "claude",
                    session: "s-rb".into(),
                    kind: "user",
                    date: "2026-11-18T12:00:10.000Z".into(),
                    text: "rolled back message".into(),
                },
            )
            .unwrap();
        assert!(ing.writer("main").unwrap().in_tx());
        ing.writer("main").unwrap().rollback().unwrap();
        assert!(!ing.writer("main").unwrap().in_tx());
        ing.writer("main").unwrap().commit().unwrap();
        assert!(!ing.writer("main").unwrap().in_tx());
        assert_eq!(rows("main").len(), main_before_bad);

        // rollback_batch reverts dirty in-memory routing and session state.
        ing.file(Record {
            message: Message {
                uid: "rb-route".into(),
                harness: "claude",
                session: "s-dirty".into(),
                kind: "user",
                date: "2026-11-18T12:00:11.000Z".into(),
                text: "dirty routed message".into(),
            },
            route: Some("tutor".into()),
            route_create: false,
            moving: None,
            directory: None,
        })
        .unwrap();
        assert_eq!(ing.memory_of("s-dirty"), "tutor");
        ing.rollback_batch();
        assert_eq!(ing.memory_of("s-dirty"), "main");
        assert!(ing.routed.is_empty());
        assert!(ing.writers.values().all(|w| !w.in_tx()));
        assert_eq!(rows("tutor").len(), tutor_before + 2);

        // A pending move whose target id has not been ingested yet stays done=0 until the rows arrive.
        let future_id = ing.writer("main").unwrap().max_id().unwrap() + 1;
        ing.state
            .execute(
                "insert into moves(uid, session, source, from_id, to_id, target, date) values(?,?,?,?,?,?,?)",
                params!["mv-future", "s-fut", "main", future_id, future_id, "jobs", "2026-11-18T12:00:12"],
            )
            .unwrap();
        ing.apply_moves().unwrap();
        let done_before: i64 = ing.state.query_row("select done from moves where uid='mv-future'", [], |r| r.get(0)).unwrap();
        assert_eq!(done_before, 0);
        ing.file(Record::new(Message {
            uid: "fut-1".into(),
            harness: "claude",
            session: "s-fut".into(),
            kind: "user",
            date: "2026-11-18T12:00:13.000Z".into(),
            text: "unique_moved_token_xyz".into(),
        }))
        .unwrap();
        ing.finish().unwrap();
        let done_after: i64 = ing.state.query_row("select done from moves where uid='mv-future'", [], |r| r.get(0)).unwrap();
        assert_eq!(done_after, 1);
        assert!(rows("jobs").iter().any(|r| r.1 == "unique_moved_token_xyz"));

        // Moved-out rows must not skew search term df counts, and grep with --kind breaks early.
        let main_ro = store::open_read("main").unwrap().unwrap();
        let moved_term = crate::search::Term::new(&main_ro, "unique_moved_token_xyz", store::has_conv_index(&main_ro), store::has_moved(&main_ro)).unwrap();
        assert_eq!(moved_term.df, 0);
        let mem = crate::search::Memory::new(&main_ro, false);
        let grep_out = mem.grep(vec!["--kind".into(), "user".into(), "--n".into(), "1".into(), "question".into()]).unwrap();
        assert!(grep_out.contains("newest 1 (there may be more"), "{grep_out}");
        drop(main_ro);

        // An existing state.db without the core_sessions.memory column migrates cleanly on Ingest::open().
        drop(ing);
        let legacy_home = dir.join("home-legacy");
        std::fs::create_dir_all(&legacy_home).unwrap();
        let legacy_db = Connection::open(legacy_home.join("state.db")).unwrap();
        legacy_db
            .execute_batch(
                "create table core_sessions(id text primary key, handle text, ephemeral integer not null, cwd text not null);
                 insert into core_sessions values('ses_old', 'h_old', 0, '/w');",
            )
            .unwrap();
        drop(legacy_db);
        // SAFETY: the only test that reads HIPPO2_HOME.
        unsafe { std::env::set_var("HIPPO2_HOME", &legacy_home) };
        let mut migrated = Ingest::open().unwrap();
        assert_eq!(migrated.core["ses_old"].memory, None);
        migrated.core_session(
            "ses_new".into(),
            crate::libri_core::Session {
                handle: Some("h_new".into()),
                ephemeral: false,
                cwd: "/w".into(),
                memory: Some("tutor".into()),
            },
        );
        migrated.finish().unwrap();
        drop(migrated);
        let reopened = Ingest::open().unwrap();
        assert_eq!(reopened.core["ses_old"].memory, None);
        assert_eq!(reopened.core["ses_new"].memory.as_deref(), Some("tutor"));
        drop(reopened);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
