//! Incremental ingest: each log file is read from the byte offset reached
//! last time, and only complete lines are taken. Every message files to the
//! memory its session is routed to (main until the session calls memory_use).
//! Offsets and memory assignments live in state.db, committed after the
//! memories, so a crash re-reads a few lines and the uid check drops the
//! repeats. Assignments are append-only events (one row per memory_use call,
//! keyed by the call's global uid); a session's memory is its latest event.

use crate::store::{self, Message, Writer};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct Record {
    pub message: Message,
    /// Set when this record is the session's call to memory_use: the memory
    /// this message and everything after it in the session files to.
    pub route: Option<String>,
}

/// A harness's log format. Each harness (Claude Code now; Codex, omp,
/// OpenCode later) lists its log files and turns one line of a file into records.
pub trait Format {
    fn files(&self) -> Vec<PathBuf>;
    fn parse(&self, path: &Path, line: &[u8], out: &mut Vec<Record>);
}

pub const DEFAULT_MEMORY: &str = "main";

pub struct Ingest {
    state: Connection,
    offsets: HashMap<PathBuf, u64>,
    routes: HashMap<String, String>,
    writers: HashMap<String, Writer>,
    host: String,
}

#[derive(Default, Debug)]
pub struct Pass {
    pub files: usize,
    pub bytes: u64,
    pub messages: u64,
}

impl Ingest {
    pub fn open() -> rusqlite::Result<Ingest> {
        std::fs::create_dir_all(store::home()).ok();
        let state = Connection::open(store::home().join("state.db"))?;
        state.execute_batch(
            "pragma journal_mode=wal;
             create table if not exists files(path text primary key, pos integer not null);
             create table if not exists assignments(uid text primary key, host text not null, harness text not null, session text not null, memory text not null, date text not null);",
        )?;
        let offsets = state
            .prepare("select path, pos from files")?
            .query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), r.get::<_, i64>(1)? as u64)))?
            .collect::<Result<_, _>>()?;
        let routes = state
            .prepare("select session, memory from assignments order by date, rowid")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(Ingest { state, offsets, routes, writers: HashMap::new(), host: store::host() })
    }

    fn writer(&mut self, name: &str) -> rusqlite::Result<&mut Writer> {
        if !self.writers.contains_key(name) {
            self.writers.insert(name.to_owned(), Writer::open(name)?);
        }
        Ok(self.writers.get_mut(name).unwrap())
    }

    /// Take in whatever the logs have gained since the last pass.
    pub fn pass(&mut self, format: &dyn Format) -> rusqlite::Result<Pass> {
        let mut done = Pass::default();
        let mut routed: Vec<[String; 6]> = Vec::new();
        let mut records = Vec::new();
        for path in format.files() {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let size = meta.len();
            let mut pos = self.offsets.get(&path).copied().unwrap_or(0);
            if size == pos {
                continue;
            }
            if size < pos {
                pos = 0; // rewritten: read again; known messages are skipped by uid
            }
            let Ok(mut file) = std::fs::File::open(&path) else { continue };
            if file.seek(SeekFrom::Start(pos)).is_err() {
                continue;
            }
            let start = pos;
            let mut reader = BufReader::with_capacity(1 << 20, file);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if line.last() != Some(&b'\n') {
                    break; // a line still being written
                }
                pos += line.len() as u64;
                records.clear();
                format.parse(&path, &line, &mut records);
                for r in records.drain(..) {
                    let session = r.message.session.clone();
                    // An assignment is recorded only when it changes the session's memory.
                    if let Some(to) = r.route.filter(|n| store::valid_name(n) && self.routes.get(&session) != Some(n)) {
                        self.routes.insert(session.clone(), to.clone());
                        let m = &r.message;
                        routed.push([store::global_uid(&self.host, m), self.host.clone(), m.harness.to_owned(), session.clone(), to, m.date.clone()]);
                    }
                    let memory = self.routes.get(&session).cloned().unwrap_or_else(|| DEFAULT_MEMORY.to_owned());
                    let host = self.host.clone();
                    if self.writer(&memory)?.add(&host, &r.message)? {
                        done.messages += 1;
                    }
                }
            }
            if pos != start {
                done.files += 1;
                done.bytes += pos - start;
                self.offsets.insert(path.clone(), pos);
                // Commit file by file: the memories first, then the offset.
                for w in self.writers.values_mut() {
                    w.commit()?;
                }
                let tx = self.state.transaction()?;
                tx.execute("insert or replace into files values(?,?)", params![path.to_string_lossy(), pos as i64])?;
                for a in routed.drain(..) {
                    tx.execute("insert or ignore into assignments values(?,?,?,?,?,?)", rusqlite::params_from_iter(a))?;
                }
                tx.commit()?;
            }
        }
        Ok(done)
    }
}
