//! One memory: a SQLite file holding every message verbatim, an FTS5 index
//! over passages of it, and the conversation's own vocabulary for spelling
//! repair. Only the daemon writes; readers open it read-only (WAL).
//!
//! `msg` is append-only. A message moved to another memory (memory_move)
//! stays in `msg` and is listed in `moved`; readers use the view `m`, which
//! leaves moved messages out.

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The kinds that carry the conversation: the person's words, the agent's,
/// and another agent's words to it (`from`, from the Libri core's log and
/// from Libri's chats and worker logs).
/// Tool calls and their output, and a child's report that its turn ended,
/// are indexed too but shown apart.
pub const CONVERSATION: [&str; 3] = ["user", "talk", "from"];

/// Characters per passage: a long reply or tool result is ranked and shown by its parts.
const PASSAGE: usize = 1600;

const SCHEMA: &str = "
pragma journal_mode=wal;
create table if not exists msg(i integer primary key, uid text unique not null, host text not null, harness text not null, session text not null, kind text not null, date text not null, text text not null);
create index if not exists msg_date on msg(date);
create index if not exists msg_session on msg(session, i);
create table if not exists moved(mid integer primary key, memory text not null);
create view if not exists m as select * from msg where i not in (select mid from moved);
create table if not exists p(id integer primary key, mid integer not null, start integer not null, len integer not null);
create index if not exists p_mid on p(mid);
create virtual table if not exists f using fts5(text, content='', tokenize='porter unicode61');
create table if not exists p_conv(id integer primary key, mid integer not null, start integer not null, len integer not null, kind text not null, date text not null, session text not null);
create index if not exists p_conv_mid on p_conv(mid);
create index if not exists p_conv_date on p_conv(date, id);
create index if not exists p_conv_session on p_conv(session, mid);
create virtual table if not exists f_conv using fts5(text, content='', tokenize='porter unicode61');
create table if not exists v(word text primary key, df integer not null) without rowid;
create table if not exists g(gram text, word text, primary key(gram, word)) without rowid;
";

pub fn home() -> PathBuf {
    std::env::var_os("HIPPO2_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&std::env::var("HOME").unwrap_or_default()).join(".local/share/hippo2"))
}

pub fn memory_path(name: &str) -> PathBuf {
    home().join("memories").join(format!("{name}.db"))
}

/// Memory names are file names: lower-case letters, digits and dashes.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn memories() -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(home().join("memories"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".db").map(str::to_owned))
        .collect();
    out.sort();
    out
}

pub fn open_read(name: &str) -> rusqlite::Result<Option<Connection>> {
    let path = memory_path(name);
    if !path.exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    let _ = c.execute_batch("pragma query_only=on; pragma mmap_size=268435456; pragma cache_size=-65536; pragma temp_store=memory;");
    Ok(Some(c))
}

/// Whether this database has a populated dedicated conversation index (`p_conv` + `f_conv`).
pub fn has_conv_index(c: &Connection) -> bool {
    let has_table = c
        .query_row("select 1 from sqlite_master where type='table' and name='p_conv'", [], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !has_table {
        return false;
    }
    c.query_row("select 1 from p_conv limit 1", [], |_| Ok(())).optional().ok().flatten().is_some()
}

/// Whether any messages in this memory have been marked moved out.
pub fn has_moved(c: &Connection) -> bool {
    c.query_row("select 1 from moved limit 1", [], |_| Ok(())).optional().ok().flatten().is_some()
}

/// A message as a log parser hands it over. `uid` is unique within the
/// harness on one host; the stored id prefixes host and harness, so rows from
/// several machines can later merge with INSERT OR IGNORE. The message table
/// is append-only: rows are never updated or deleted.
pub struct Message {
    pub uid: String,
    pub harness: &'static str,
    pub session: String,
    pub kind: &'static str,
    pub date: String,
    pub text: String,
}

/// A stored message, with its global uid.
pub struct Stored {
    pub uid: String,
    pub host: String,
    pub harness: String,
    pub session: String,
    pub kind: String,
    pub date: String,
    pub text: String,
}

/// A memory open for writing, opening a scoped `BEGIN IMMEDIATE` transaction
/// only when writes occur and closing it on `commit` or `rollback`.
pub struct Writer {
    c: Connection,
    words: HashMap<String, i64>,
    in_tx: bool,
    pub added: u64,
}

impl Writer {
    pub fn open(name: &str) -> rusqlite::Result<Writer> {
        Self::open_path(&memory_path(name))
    }

    pub fn open_path(path: &Path) -> rusqlite::Result<Writer> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
        }
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        c.execute_batch(SCHEMA)?;
        c.execute_batch(
            "pragma synchronous=normal; pragma cache_size=-65536; pragma temp_store=memory; \
             pragma wal_autocheckpoint=8000; pragma journal_size_limit=67108864;",
        )?;
        ensure_conv_index(&c)?;
        Ok(Writer { c, words: HashMap::new(), in_tx: false, added: 0 })
    }

    fn ensure_tx(&mut self) -> rusqlite::Result<()> {
        if !self.in_tx {
            self.c.execute_batch("begin immediate")?;
            self.in_tx = true;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn in_tx(&self) -> bool {
        self.in_tx
    }

    pub fn max_id(&self) -> rusqlite::Result<i64> {
        self.c.query_row("select coalesce(max(i), 0) from msg", [], |r| r.get(0))
    }

    /// Store a message unless its uid is already stored. Returns whether it was new.
    pub fn add(&mut self, host: &str, m: &Message) -> rusqlite::Result<bool> {
        self.add_row(&Stored {
            uid: global_uid(host, m),
            host: host.to_owned(),
            harness: m.harness.to_owned(),
            session: m.session.clone(),
            kind: m.kind.to_owned(),
            date: m.date.clone(),
            text: m.text.clone(),
        })
    }

    fn add_row(&mut self, m: &Stored) -> rusqlite::Result<bool> {
        if m.text.trim().is_empty() {
            return Ok(false);
        }
        self.ensure_tx()?;
        let n = self.c.execute(
            "insert or ignore into msg(uid, host, harness, session, kind, date, text) values(?,?,?,?,?,?,?)",
            params![m.uid, m.host, m.harness, m.session, m.kind, m.date, m.text],
        )?;
        if n == 0 {
            return Ok(false);
        }
        let mid = self.c.last_insert_rowid();
        let is_conv = CONVERSATION.contains(&m.kind.as_str());
        let parts = passages(&m.text);
        let mut ip = self.c.prepare_cached("insert into p(mid, start, len) values(?,?,?)")?;
        let mut ifts = self.c.prepare_cached("insert into f(rowid, text) values(?,?)")?;
        let mut ipc = if is_conv {
            Some(self.c.prepare_cached("insert into p_conv(mid, start, len, kind, date, session) values(?,?,?,?,?,?)")?)
        } else {
            None
        };
        let mut iftsc = if is_conv {
            Some(self.c.prepare_cached("insert into f_conv(rowid, text) values(?,?)")?)
        } else {
            None
        };
        for &(s, l) in &parts {
            let slice = &m.text[s..s + l];
            ip.execute(params![mid, s as i64, l as i64])?;
            ifts.execute(params![self.c.last_insert_rowid(), slice])?;
            if let (Some(ipc), Some(iftsc)) = (ipc.as_mut(), iftsc.as_mut()) {
                ipc.execute(params![mid, s as i64, l as i64, m.kind, m.date, m.session])?;
                iftsc.execute(params![self.c.last_insert_rowid(), slice])?;
            }
        }
        if is_conv {
            let mut seen = std::collections::HashSet::new();
            for w in vocabulary_words(&m.text) {
                if seen.insert(w.clone()) {
                    *self.words.entry(w).or_default() += 1;
                }
            }
        }
        self.added += 1;
        Ok(true)
    }

    /// Whether a message from the same session at the same second, of the
    /// same kind and text, is already stored: the backfill's duplicate check.
    pub fn holds(&self, m: &Message) -> rusqlite::Result<bool> {
        self.c
            .query_row(
                "select 1 from msg where date=? and session=? and kind=? and text=? limit 1",
                params![m.date, m.session, m.kind, m.text],
                |_| Ok(()),
            )
            .optional()
            .map(|x| x.is_some())
    }

    /// Whether a session is stored from its live log (not from the backfill).
    pub fn has_live_session(&self, harness: &str, session: &str) -> rusqlite::Result<bool> {
        self.c
            .query_row("select 1 from msg where session=? and harness=? and uid not glob '*:hippo:*' limit 1", params![session, harness], |_| Ok(()))
            .optional()
            .map(|x| x.is_some())
    }

    /// The messages of a's session from a to b that are here (not moved out).
    pub fn range(&self, a: i64, b: i64) -> rusqlite::Result<Vec<(i64, Stored)>> {
        let mut st = self.c.prepare(
            "select i, uid, host, harness, session, kind, date, text from m where session=(select session from msg where i=?1) and i between ?1 and ?2 order by i",
        )?;
        st.query_map(params![a.min(b), a.max(b)], |r| {
            Ok((r.get(0)?, Stored { uid: r.get(1)?, host: r.get(2)?, harness: r.get(3)?, session: r.get(4)?, kind: r.get(5)?, date: r.get(6)?, text: r.get(7)? }))
        })?
        .collect()
    }

    /// Take in messages moved here from another memory. One moved here
    /// before and away again is simply shown again.
    pub fn take_in(&mut self, rows: &[(i64, Stored)]) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.ensure_tx()?;
        for (_, m) in rows {
            if !self.add_row(m)? {
                self.c.execute("delete from moved where mid=(select i from msg where uid=?)", [&m.uid])?;
            }
        }
        Ok(())
    }

    pub fn mark_moved(&mut self, rows: &[(i64, Stored)], to: &str) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.ensure_tx()?;
        for (i, _) in rows {
            self.c.execute("insert or replace into moved values(?,?)", params![i, to])?;
        }
        Ok(())
    }

    /// Fold the vocabulary counts in and commit everything added since the last commit.
    pub fn commit(&mut self) -> rusqlite::Result<()> {
        if !self.in_tx && self.words.is_empty() {
            return Ok(());
        }
        self.ensure_tx()?;
        {
            let mut up = self.c.prepare_cached("update v set df=df+? where word=?")?;
            let mut ins = self.c.prepare_cached("insert into v values(?,?)")?;
            let mut gram = self.c.prepare_cached("insert or ignore into g values(?,?)")?;
            for (w, &k) in &self.words {
                if up.execute(params![k, w])? == 0 {
                    ins.execute(params![w, k])?;
                    for x in grams(w) {
                        gram.execute(params![x, w])?;
                    }
                }
            }
        }
        self.c.execute_batch("commit")?;
        self.in_tx = false;
        self.words.clear();
        Ok(())
    }

    /// Discard everything added since the last commit.
    pub fn rollback(&mut self) -> rusqlite::Result<()> {
        self.words.clear();
        if self.in_tx {
            self.in_tx = false;
            self.c.execute_batch("rollback")?;
        }
        Ok(())
    }
}

/// Self-healing migration: populate `p_conv` + `f_conv` for any conversation
/// rows in `msg` past `max(p_conv.mid)` (either a one-time backfill on older
/// databases or catching up rows written by an older daemon binary). Covers
/// only conversation rows (`user`, `talk`, `from`, ~5% of total bytes).
fn ensure_conv_index(c: &Connection) -> rusqlite::Result<()> {
    let max_conv_mid: i64 = c.query_row("select coalesce(max(mid), 0) from p_conv", [], |r| r.get(0))?;
    let missing = c
        .query_row(
            "select 1 from msg where i > ? and kind in ('user','talk','from') limit 1",
            [max_conv_mid],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !missing {
        return Ok(());
    }
    c.execute_batch("begin immediate")?;
    let res = (|| -> rusqlite::Result<()> {
        let mut st = c.prepare("select i, kind, date, session, text from msg where i > ? and kind in ('user','talk','from') order by i")?;
        let mut ipc = c.prepare("insert into p_conv(mid, start, len, kind, date, session) values(?,?,?,?,?,?)")?;
        let mut iftsc = c.prepare("insert into f_conv(rowid, text) values(?,?)")?;
        let mut q = st.query([max_conv_mid])?;
        while let Some(r) = q.next()? {
            let (mid, kind, date, session, text): (i64, String, String, String, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            for (s, l) in passages(&text) {
                ipc.execute(params![mid, s as i64, l as i64, kind, date, session])?;
                iftsc.execute(params![c.last_insert_rowid(), &text[s..s + l]])?;
            }
        }
        Ok(())
    })();
    match res {
        Ok(()) => c.execute_batch("commit"),
        Err(e) => {
            let _ = c.execute_batch("rollback");
            Err(e)
        }
    }
}

pub fn global_uid(host: &str, m: &Message) -> String {
    format!("{host}:{}:{}:{}", m.harness, m.session, m.uid)
}

/// This machine's name, stored on every row and in every id.
pub fn host() -> String {
    unsafe extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
    }
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a writable 256-byte buffer; we cap the length and
    // search for NUL before converting to UTF-8.
    let rc = unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "unknown".into()
}

/// (start, length) in bytes of each part of a text; every byte is in one part,
/// and parts break at a line or a space where one is near.
pub fn passages(t: &str) -> Vec<(usize, usize)> {
    if t.len() <= PASSAGE * 3 / 2 {
        return vec![(0, t.len())];
    }
    let mut out = Vec::new();
    let mut s = 0;
    while s < t.len() {
        let mut e = floor(t, (s + PASSAGE).min(t.len()));
        if e < t.len() {
            let lo = floor(t, s + PASSAGE / 2);
            let k = t[lo..e].rfind('\n').or_else(|| t[lo..e].rfind(' '));
            if let Some(k) = k {
                e = lo + k + 1;
            }
        }
        if e <= s {
            e = ceil(t, s + 1);
        }
        out.push((s, e - s));
        s = e;
    }
    out
}

pub fn floor(t: &str, mut i: usize) -> usize {
    i = i.min(t.len());
    while !t.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn ceil(t: &str, mut i: usize) -> usize {
    i = i.min(t.len());
    while !t.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Words of 3 to 24 ASCII letters standing alone (not part of a longer
/// run of letters and digits): the dictionary for spelling repair.
pub fn vocabulary_words(t: &str) -> impl Iterator<Item = String> + '_ {
    t.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| (3..=24).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(|w| w.to_ascii_lowercase())
}

pub fn grams(w: &str) -> std::collections::BTreeSet<String> {
    let w: Vec<char> = format!("^{w}$").chars().collect();
    w.windows(3).map(|x| x.iter().collect()).collect()
}
