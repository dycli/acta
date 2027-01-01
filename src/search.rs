//! The read-only tools: recall, open, around, timeline, day, grep, recent.
//!
//! Performance architecture:
//! - Conversation messages (`user`, `talk`, `from` — ~5% of total bytes) live
//!   in their own `p_conv` + `f_conv` FTS5 index with `(kind, date, session)`
//!   stored directly on `p_conv`, so candidate gathering never touches the
//!   multi-GB `msg` table.
//! - When `moved` is empty (the common case), anti-joins against `moved` are
//!   skipped completely.
//! - Long natural-language queries cap broad `OR` fanout to the 6 rarest
//!   terms while adding a high-weight `AND` list of the 3–4 rarest terms.
//! - `grep` accelerates literal-containing regexes via FTS5 + `g` trigrams.

use crate::store::{CONVERSATION, ceil, floor, grams, has_conv_index, has_moved};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value as Sql};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::sync::LazyLock;

type R<T> = rusqlite::Result<T>;
/// A range of stored times, [start, end).
type Span = (String, String);
type Lists = HashMap<&'static str, Vec<i64>>;

static STOP: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "a an the of to in on at for from by with and or not is are was were be been do does did done have has had i me my we our us you your it
its this that these those what which who when where why how there here as if then than so but about into out up down over after before now still just
any some all no yes can could would should will shall may might must tell asked ask say said says get got make made use used need want wanted like
thing things didn don doesn wasn isn aren won haven hasn wouldn couldn shouldn actually really ever yet latest currently current exactly remember
forgot talked mentioned please much many because regarding happened happen
arent cant didnt doesnt dont hadnt hasnt havent isnt mustnt shouldnt wasnt werent wont wouldnt couldnt
im ive ill youre youve youll theyre theyve weve thats whats whos wheres heres theres lets
gonna wanna gotta kinda sorta tbh imo lmao lol yeah yep nope ok okay alright"
        .split_whitespace()
        .collect()
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());
static HEXID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{6,40}$").unwrap());
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d\d-\d\d$").unwrap());
static PIECE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)"|([^"\s][^"]*)"#).unwrap());
const MONTHS: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

/// Split a line into arguments as a shell would for plain and quoted words.
/// Only treats `'` as a quote when it opens a word (so mid-word apostrophes
/// like `Libri's` or `wasn't` are preserved instead of swallowing the query).
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    let chars: Vec<char> = s.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        match quote {
            Some(q) if ch == q => {
                // Closing single quote only if at end of input or followed by whitespace/punctuation.
                let next_ok = chars.get(idx + 1).is_none_or(|c| !c.is_alphanumeric());
                if q == '\'' && !next_ok {
                    cur.push(ch);
                } else {
                    quote = None;
                }
            }
            Some(_) => cur.push(ch),
            None if ch == '"' || (ch == '\'' && cur.is_empty()) => {
                quote = Some(ch);
                any = true
            }
            None if ch.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false
            }
            None => cur.push(ch),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn take(a: &mut Vec<String>, name: &str) -> Option<String> {
    let k = a.iter().position(|x| x == name)?;
    a.remove(k);
    (k < a.len()).then(|| a.remove(k))
}

fn flag(a: &mut Vec<String>, name: &str) -> bool {
    let k = a.iter().position(|x| x == name);
    if let Some(k) = k {
        a.remove(k);
    }
    k.is_some()
}

pub fn stem(w: &str) -> &str {
    for s in ["ations", "ation", "ments", "ment", "ing", "ies", "ed", "es", "ly", "s"] {
        if w.ends_with(s) && w.chars().count() - s.chars().count() >= 4 {
            return &w[..w.len() - s.len()];
        }
    }
    w
}

pub fn one_line(t: &str, n: usize) -> String {
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = t.chars().count();
    if len <= n + 20 {
        t
    } else {
        format!("{} …[{} more]", t.chars().take(n).collect::<String>(), len - n)
    }
}

fn when(d: &str) -> String {
    crate::time::local(d)
}

fn in_list(n: usize) -> String {
    vec!["?"; n].join(",")
}

fn count_fts(c: &Connection, fts: &str, use_conv: bool, has_moved: bool) -> R<i64> {
    match (use_conv, has_moved) {
        (true, false) => c.query_row("select count(*) from f_conv where f_conv match ?", [fts], |r| r.get(0)),
        (true, true) => c.query_row(
            "select count(*) from f_conv join p_conv on p_conv.id=f_conv.rowid where f_conv match ? and p_conv.mid not in (select mid from moved)",
            [fts],
            |r| r.get(0),
        ),
        (false, false) => c.query_row("select count(*) from f where f match ?", [fts], |r| r.get(0)),
        (false, true) => c.query_row(
            "select count(*) from f join p on p.id=f.rowid where f match ? and p.mid not in (select mid from moved)",
            [fts],
            |r| r.get(0),
        ),
    }
}

/// One search term: a word (stemmed), an exact phrase, or an id prefix,
/// with any other spellings it also matches.
pub struct Term {
    pub raw: String,
    pub toks: Vec<String>,
    forms: Vec<(String, String)>,
    pub fts: String,
    pub rx: Regex,
    /// Conversation passage frequency (or all-passage df when `f_conv` is absent).
    pub df: i64,
    /// Tool/all-passage frequency, checked lazily only when `df == 0`.
    pub df_all: i64,
}

impl Term {
    pub fn new(c: &Connection, raw: &str, has_conv: bool, has_moved: bool) -> R<Term> {
        let toks = TOKEN.find_iter(&raw.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
        let mut t = Term { raw: raw.to_owned(), toks, forms: vec![], fts: String::new(), rx: Regex::new("^$").unwrap(), df: 0, df_all: 0 };
        t.also(c, raw, has_conv, has_moved)?;
        Ok(t)
    }

    /// Add a spelling: the term matches any of its spellings.
    pub fn also(&mut self, c: &Connection, raw: &str, has_conv: bool, has_moved: bool) -> R<()> {
        let toks: Vec<String> = TOKEN.find_iter(&raw.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
        let (f, r) = if toks.len() > 1 {
            (format!("\"{}\"", toks.join(" ")), toks.iter().map(|t| regex::escape(t)).collect::<Vec<_>>().join(r"\W+"))
        } else if HEXID.is_match(&toks[0]) && toks[0].bytes().any(|b| b.is_ascii_digit()) {
            (format!("\"{}\"*", toks[0]), format!(r"\b{}", regex::escape(&toks[0]))) // a commit or id, perhaps shortened
        } else {
            (format!("\"{}\"", toks[0]), format!(r"\b{}", regex::escape(stem(&toks[0]))))
        };
        self.forms.push((f, r));
        self.fts = if self.forms.len() == 1 {
            self.forms[0].0.clone()
        } else {
            format!("({})", self.forms.iter().map(|x| x.0.as_str()).collect::<Vec<_>>().join(" OR "))
        };
        self.rx = Regex::new(&format!("(?i){}", self.forms.iter().map(|x| x.1.as_str()).collect::<Vec<_>>().join("|"))).unwrap();
        self.df = count_fts(c, &self.fts, has_conv, has_moved)?;
        self.df_all = if has_conv && self.df == 0 { count_fts(c, &self.fts, false, has_moved)? } else { self.df };
        Ok(())
    }

    fn exact(&self) -> bool {
        self.toks.len() > 1 || self.fts.contains('*') || self.raw.bytes().any(|b| b.is_ascii_digit())
    }

    fn eff_df(&self) -> i64 {
        if self.df > 0 { self.df } else { self.df_all }
    }
}

/// A message's best passage for a set of terms.
#[derive(Clone)]
struct Hit {
    s: f64,
    f: f64,
    mid: i64,
    start: usize,
    at: usize,
    kind: String,
    date: String,
    session: String,
    cover: HashSet<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Human,
    Cron,
    Worker,
}

/// Resolves a `d2` profile name (from `D2_SESSION` / `ACTA_PROFILE` / explicit
/// `profile` param) to the native session IDs recorded in
/// `~/.local/state/d2/sessions/<profile>.json` so `recall` can softly boost
/// same-profile history inside one unified `main.db`.
pub fn profile_sessions(profile: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let profile = profile.trim();
    if profile.is_empty() || profile.contains(['/', '\\']) || profile.contains("..") {
        return out;
    }
    let root = std::env::var_os("D2_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
            home.join(".local/state/d2")
        });
    let path = root.join("sessions").join(format!("{profile}.json"));
    let Ok(raw) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return out;
    };
    if let Some(map) = v["resume_ids"].as_object() {
        for val in map.values().filter_map(|x| x.as_str()) {
            let s = val.trim();
            if s.is_empty() {
                continue;
            }
            out.insert(s.to_owned());
            // `omp` stores full `.jsonl` paths in `resume_ids`; `acta` indexes
            // the stem after `<timestamp>_` as the session id.
            if let Some(stem) = std::path::Path::new(s).file_stem().and_then(|x| x.to_str()) {
                out.insert(stem.to_owned());
                if let Some((_, id)) = stem.split_once('_') {
                    out.insert(id.to_owned());
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Scope {
    Conv,
    Tool { broad: bool },
}

struct Row {
    mid: i64,
    start: i64,
    len: i64,
    kind: String,
    date: String,
    session: String,
}

pub struct Memory<'a> {
    pub c: &'a Connection,
    pub spell: bool,
    has_conv: bool,
    has_moved: bool,
}

impl<'a> Memory<'a> {
    pub fn new(c: &'a Connection, spell: bool) -> Self {
        Self { c, spell, has_conv: has_conv_index(c), has_moved: has_moved(c) }
    }

    fn msg_table(&self) -> &'static str {
        if self.has_moved { "m" } else { "msg" }
    }

    fn text(&self, mid: i64) -> R<String> {
        let sql = format!("select text from {} where i=?", self.msg_table());
        self.c.query_row(&sql, [mid], |r| r.get(0))
    }

    /// A local day or a message id as a bound on stored times: the start of
    /// the day or message, or (for an end) just past it. Ids are not in time
    /// order across sessions, so every range is a range of times.
    fn bound(&self, x: Option<String>, end: bool) -> R<Option<String>> {
        let Some(x) = x else { return Ok(None) };
        if let Ok(n) = x.parse::<i64>() {
            let sql = format!("select date from {} where i=?", self.msg_table());
            let d: Option<String> = self.c.query_row(&sql, [n], |r| r.get(0)).optional()?;
            return Ok(d.map(|d| if end { format!("{d}~") } else { d }));
        }
        if let Some((a, b)) = crate::time::day_range(&x) {
            return Ok(Some(if end { b } else { a }));
        }
        // '~' sorts after any time that begins with x
        Ok(Some(if end { format!("{x}~") } else { x }))
    }

    fn span(&self, a: &mut Vec<String>) -> R<(String, String)> {
        let on = take(a, "--on");
        let (mut lo, mut hi) = (self.bound(take(a, "--from"), false)?, self.bound(take(a, "--to"), true)?);
        if on.is_some() {
            lo = self.bound(on.clone(), false)?;
            hi = self.bound(on, true)?;
        }
        Ok((lo.unwrap_or_default(), hi.unwrap_or_else(|| "~".into())))
    }

    fn kinds(a: &mut Vec<String>) -> Option<Vec<String>> {
        take(a, "--kind").map(|k| k.split(',').map(str::to_owned).collect())
    }

    /// Days and months the words name ("October 9", "Oct 9", "2026-10-09",
    /// "in August", "mid-August", "late September", "yesterday", "today") as
    /// time ranges that hold messages, and the remaining search words.
    fn named_times(&self, words: &[String]) -> R<(Vec<Span>, Vec<String>)> {
        let (mut out, mut keep) = (vec![], vec![]);
        let day_rx = Regex::new(r"^(\d{1,2})(st|nd|rd|th)?$").unwrap();
        let tbl = if self.has_conv { "p_conv" } else { self.msg_table() };
        let years: (Option<String>, Option<String>) = self.c.query_row(&format!("select min(date), max(date) from {tbl}"), [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let year = |d: Option<String>| d.and_then(|d| d.get(..4)?.parse::<i32>().ok());
        let (y0, y1) = (year(years.0).unwrap_or(0), year(years.1).unwrap_or(-1));
        let mut push_span = |a: String, b: String| -> R<()> {
            let any: Option<i64> = self
                .c
                .query_row(&format!("select 1 from {tbl} where date>=? and date<? limit 1"), [&a, &b], |r| r.get(0))
                .optional()?;
            if any.is_some() {
                out.push((a, b));
            }
            Ok(())
        };
        let month_of = |s: &str, allow_may: bool| -> Option<usize> {
            MONTHS.iter().position(|m| {
                if s == "may" {
                    allow_may && *m == "may"
                } else {
                    s == *m || (s.len() == 3 && m.starts_with(s))
                }
            })
        };
        let mut k = 0;
        while k < words.len() {
            let raw_low = words[k].to_lowercase();
            let w = raw_low.trim_matches(|c| ".,;:?!()[]'".contains(c));
            let nxt_raw = words.get(k + 1).map(|x| x.to_lowercase()).unwrap_or_default();
            let nxt = nxt_raw.trim_matches(|c| ".,;:?!()[]'".contains(c));
            let prev_is_prep = k > 0 && matches!(words[k - 1].to_lowercase().trim_matches(|c| ".,;:?!()[]'".contains(c)), "in" | "during" | "from" | "of" | "early" | "mid" | "late");

            // Handle "mid-August", "late-August", "early-September"
            if let Some(rest) = w.strip_prefix("mid-").or_else(|| w.strip_prefix("late-")).or_else(|| w.strip_prefix("early-"))
                && let Some(mo) = month_of(rest, true)
            {
                for y in y0..=y1 {
                    if let Some((a, b)) = crate::time::month_range(y, (mo + 1) as i8) {
                        push_span(a, b)?;
                    }
                }
                k += 1;
                continue;
            }
            // Handle "early/mid/late August"
            if matches!(w, "early" | "mid" | "late")
                && let Some(mo) = month_of(nxt, true)
            {
                for y in y0..=y1 {
                    if let Some((a, b)) = crate::time::month_range(y, (mo + 1) as i8) {
                        push_span(a, b)?;
                    }
                }
                k += 2;
                continue;
            }
            // Handle "October 9" / "Oct 9th"
            if let (Some(mo), Some(d)) = (month_of(w, false), day_rx.captures(nxt)) {
                let md = format!("{:02}-{:02}", mo + 1, d[1].parse::<u32>().unwrap());
                for y in y0..=y1 {
                    if let Some((a, b)) = crate::time::day_range(&format!("{y:04}-{md}")) {
                        push_span(a, b)?;
                    }
                }
                k += 2;
                continue;
            }
            // Standalone full month name ("August", "September", "October", or "in May")
            if let Some(mo) = month_of(w, prev_is_prep)
                && (w.len() >= 4 || prev_is_prep)
                && !words[k].contains('"')
            {
                for y in y0..=y1 {
                    if let Some((a, b)) = crate::time::month_range(y, (mo + 1) as i8) {
                        push_span(a, b)?;
                    }
                }
                k += 1;
                continue;
            }
            if DATE.is_match(w) {
                let md = &w[5..];
                for y in y0..=y1 {
                    if let Some((a, b)) = crate::time::day_range(&format!("{y:04}-{md}")) {
                        push_span(a, b)?;
                    }
                }
                k += 1;
                continue;
            }
            if w == "yesterday" {
                if let Some((a, b)) = crate::time::day_range(&crate::time::local_yesterday()) {
                    push_span(a, b)?;
                }
                k += 1;
                continue;
            }
            if w == "today" {
                if let Some((a, b)) = crate::time::day_range(&crate::time::local_today()) {
                    push_span(a, b)?;
                }
                k += 1;
                continue;
            }
            keep.push(words[k].clone());
            k += 1;
        }
        Ok((out, keep))
    }

    fn terms(&self, words: &[String], notes: &mut Vec<String>, allow_phrase_fallback: bool) -> R<Vec<Term>> {
        let mut out: Vec<Term> = vec![];
        let mut seen: HashSet<String> = HashSet::new();
        for w in words {
            for cap in PIECE.captures_iter(w) {
                let pieces: Vec<String> = if let Some(ph) = cap.get(1) {
                    vec![ph.as_str().to_owned()]
                } else {
                    let bare = cap.get(2).unwrap().as_str();
                    if bare.trim().contains(' ') && w.trim() == bare.trim() {
                        vec![bare.to_owned()]
                    } else {
                        bare.split_whitespace().map(str::to_owned).collect()
                    }
                };
                for piece in pieces {
                    let mut piece = piece.trim().trim_matches(|c| ".,;:?!()[]'\u{2018}\u{2019}".contains(c)).to_owned();
                    // Normalize English possessives ("Libri's" -> "Libri", "Noor’s" -> "Noor")
                    // and contractions ("what's" -> "what", "wasn't" -> "wasn").
                    for suf in ["'s", "\u{2019}s", "'t", "\u{2019}t", "'re", "\u{2019}re", "'ve", "\u{2019}ve", "'ll", "\u{2019}ll"] {
                        if let Some(stem_p) = piece.strip_suffix(suf)
                            && stem_p.len() >= 2
                            && !stem_p.contains(' ')
                        {
                            piece = stem_p.to_owned();
                            break;
                        }
                    }
                    let toks: Vec<String> = TOKEN.find_iter(&piece.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
                    let key = piece.to_lowercase();
                    if toks.is_empty() || (toks.len() == 1 && STOP.contains(toks[0].as_str())) || seen.contains(&key) {
                        continue;
                    }
                    seen.insert(key);
                    let t = Term::new(self.c, &piece, self.has_conv, self.has_moved)?;
                    if t.eff_df() == 0 && toks.len() > 1 && piece.contains(' ') {
                        if !allow_phrase_fallback {
                            out.push(t);
                            continue;
                        }
                        notes.push(format!("the exact phrase '{piece}' occurs nowhere; searched its words instead"));
                        for x in toks {
                            if !STOP.contains(x.as_str()) && seen.insert(x.clone()) {
                                out.push(Term::new(self.c, &x, self.has_conv, self.has_moved)?);
                            }
                        }
                        continue;
                    }
                    out.push(t);
                }
            }
        }
        if self.spell {
            crate::spell::repair(self.c, &mut out, &mut seen, notes, self.has_conv, self.has_moved)?;
        }
        Ok(out)
    }

    /// Passages worth ranking, and the ranked lists of messages they come from.
    fn gather(&self, ts: &[Term], days: &[Span], (lo, hi): (&str, &str), kinds: &[String], scope: Scope) -> R<(HashMap<i64, Row>, Lists)> {
        let (tool, broad_tool) = match scope {
            Scope::Conv => (false, false),
            Scope::Tool { broad } => (true, broad),
        };
        let use_conv = !tool && self.has_conv && kinds.iter().all(|k| CONVERSATION.contains(&k.as_str()));
        let live: Vec<&Term> = ts
            .iter()
            .filter(|t| if use_conv { t.df > 0 } else { t.eff_df() > 0 })
            .collect();
        let mut rows: HashMap<i64, Row> = HashMap::new();
        let mut lists: Lists = HashMap::new();
        if live.is_empty() {
            return Ok((rows, lists));
        }

        let moved_clause = if self.has_moved {
            if use_conv { "and p_conv.mid not in (select mid from moved) " } else { "and p.mid not in (select mid from moved) " }
        } else {
            ""
        };

        let base = if use_conv {
            format!(
                "select p_conv.id, p_conv.mid, p_conv.start, p_conv.len, p_conv.kind, p_conv.date, p_conv.session \
                 from f_conv join p_conv on p_conv.id=f_conv.rowid \
                 where f_conv match ? and p_conv.date>=? and p_conv.date<? {moved_clause}and p_conv.kind in ({}) ",
                in_list(kinds.len())
            )
        } else {
            let tbl = self.msg_table();
            format!(
                "select p.id, p.mid, p.start, p.len, m.kind, m.date, m.session \
                 from f join p on p.id=f.rowid join {tbl} as m on m.i=p.mid \
                 where f match ? and m.date>=? and m.date<? and m.kind {}in ({}) ",
                if tool { "not " } else { "" },
                in_list(kinds.len())
            )
        };
        let fts_name = if use_conv { "f_conv" } else { "f" };
        let date_col = if use_conv { "p_conv.date desc, p_conv.id desc" } else { "m.date desc, p.id desc" };

        let mut run = |name: &'static str, q: &str, order: &str, n: usize, a: &str, b: &str| -> R<usize> {
            let mut st = self.c.prepare_cached(&format!("{base}order by {order} limit {n}"))?;
            let mut args: Vec<Sql> = vec![Sql::Text(q.to_owned()), Sql::Text(a.to_owned()), Sql::Text(b.to_owned())];
            args.extend(kinds.iter().map(|k| Sql::Text(k.clone())));
            let got = lists.entry(name).or_default();
            let before = got.len();
            let mut q = st.query(params_from_iter(args))?;
            while let Some(r) = q.next()? {
                let mid: i64 = r.get(1)?;
                rows.entry(r.get(0)?).or_insert(Row {
                    mid,
                    start: r.get(2)?,
                    len: r.get(3)?,
                    kind: r.get(4)?,
                    date: r.get(5)?,
                    session: r.get(6)?,
                });
                if !got.contains(&mid) {
                    got.push(mid);
                }
            }
            Ok(got.len() - before)
        };

        let mut rare = live.clone();
        rare.sort_by_key(|t| t.eff_df());

        // Cap broad OR fanout to the 8 rarest/most-informative terms (plus any exact/id
        // terms) so 12-word NL questions stay blazing fast without dropping rare ids.
        let mut or_terms: Vec<&Term> = rare.iter().take(if tool { 4 } else { 8 }).copied().collect();
        for t in live.iter().filter(|t| t.exact()) {
            if !or_terms.iter().any(|x| x.fts == t.fts) {
                or_terms.push(t);
            }
        }
        let top_or = or_terms.iter().map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" OR ");
        let pair_and = rare.iter().take(2).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" AND ");

        if tool {
            // Fast AND pass on tool traffic (~0.8ms); only run broad OR if conv was weak.
            let got_and = if rare.len() >= 2 {
                run("pool", &pair_and, &format!("bm25({fts_name})"), 30, lo, hi)?
            } else {
                run("bm25", &top_or, &format!("bm25({fts_name})"), 30, lo, hi)?
            };
            // Only run single-term exact against huge tool FTS for selective ids/phrases,
            // never for common numbers like "1", "4", "0.9.61" that scan hundreds of thousands of rows.
            for t in live
                .iter()
                .filter(|t| t.fts.contains('*') || (t.toks.len() > 1 && t.df <= 25) || (t.exact() && t.df <= 10))
                .take(3)
            {
                run("exact", &t.fts, &format!("bm25({fts_name})"), 8, lo, hi)?;
            }
            if broad_tool || got_and == 0 {
                run("bm25", &top_or, &format!("bm25({fts_name})"), 45, lo, hi)?;
            }
            run("new", &pair_and, date_col, 15, lo, hi)?;
        } else {
            if rare.len() >= 3 {
                let all_and = rare.iter().take(4).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" AND ");
                run("all", &all_and, &format!("bm25({fts_name})"), 40, lo, hi)?;
            }
            if rare.len() >= 2 {
                run("pool", &pair_and, &format!("bm25({fts_name})"), 60, lo, hi)?;
            }
            run("bm25", &top_or, &format!("bm25({fts_name})"), 200, lo, hi)?;
            let got_new = run("new", &pair_and, date_col, 30, lo, hi)?;
            if got_new < 5 && rare.len() >= 2 {
                let recent_or = rare.iter().take(3).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" OR ");
                run("new", &recent_or, date_col, 20, lo, hi)?;
            }
            for t in live.iter().filter(|t| t.exact()).take(5) {
                run("exact", &t.fts, &format!("bm25({fts_name})"), 8, lo, hi)?;
                run("exact", &t.fts, date_col, 6, lo, hi)?;
            }
            for (a, b) in days.iter().take(2) {
                let d_lo = lo.max(a.as_str());
                let d_hi = hi.min(b.as_str());
                if d_lo < d_hi {
                    if rare.len() >= 2 {
                        run("day", &pair_and, &format!("bm25({fts_name})"), 20, d_lo, d_hi)?;
                    }
                    run("day", &top_or, &format!("bm25({fts_name})"), 30, d_lo, d_hi)?;
                }
            }
        }
        Ok((rows, lists))
    }

    /// Per message, its best passage: rare words count for more than common
    /// ones, words found close together for more than words scattered.
    fn score(&self, rows: &HashMap<i64, Row>, ts: &[Term], n_pass: i64) -> R<HashMap<i64, Hit>> {
        let idf: Vec<f64> = ts.iter().map(|t| (1.0 + n_pass as f64 / (1.0 + t.eff_df() as f64)).ln()).collect();
        let total = idf.iter().sum::<f64>().max(1e-9);
        let mut best: HashMap<i64, Hit> = HashMap::new();
        let sql = format!("select cast(substr(cast(text as blob), ?, ?) as text) from {} where i=?", self.msg_table());
        let mut st = self.c.prepare_cached(&sql)?;
        // Sort by (mid, start) for sequential SQLite page-cache locality.
        let mut pids: Vec<&i64> = rows.keys().collect();
        pids.sort_by_key(|pid| (rows[*pid].mid, rows[*pid].start));
        for pid in pids {
            let r = &rows[pid];
            let text: String = st.query_row(params![r.start + 1, r.len, r.mid], |x| x.get(0))?;
            let mut pos: Vec<(usize, usize)> = ts.iter().enumerate().flat_map(|(k, t)| t.rx.find_iter(&text).map(move |m| (m.start(), k))).collect();
            pos.sort();
            let cover: HashSet<usize> = pos.iter().map(|p| p.1).collect();
            let (mut win, mut at, mut j) = (0.0, 0, 0);
            for a in 0..pos.len() {
                // the 420-character stretch holding the most weight of distinct words
                while pos[j].0 + 420 < pos[a].0 {
                    j += 1;
                }
                let w: f64 = pos[j..=a].iter().map(|p| p.1).collect::<HashSet<_>>().iter().map(|&k| idf[k]).sum();
                if w > win {
                    win = w;
                    at = pos[j].0;
                }
            }
            let s = (cover.iter().map(|&k| idf[k]).sum::<f64>() + 0.6 * win) / total;
            if best.get(&r.mid).is_none_or(|h| s > h.s) {
                best.insert(
                    r.mid,
                    Hit { s, f: 0.0, mid: r.mid, start: r.start as usize, at, kind: r.kind.clone(), date: r.date.clone(), session: r.session.clone(), cover },
                );
            }
        }
        Ok(best)
    }

    /// Reciprocal-rank fusion of the lists: a message several lists rank high
    /// beats one a single list ranks first.
    fn ranked(&self, ts: &[Term], days: &[Span], span: (&str, &str), kinds: &[String], scope: Scope, n_pass: i64) -> R<Vec<Hit>> {
        const WEIGHT: [(&str, f64, usize); 7] =
            [("all", 1.2, 30), ("pool", 0.9, 40), ("bm25", 1.3, 40), ("cover", 1.2, 40), ("exact", 1.5, 30), ("day", 3.0, 20), ("new", 1.2, 15)];
        let (rows, mut lists) = self.gather(ts, days, span, kinds, scope)?;
        let mut hits = self.score(&rows, ts, n_pass)?;
        let mut cover: Vec<i64> = hits.keys().copied().collect();
        cover.sort_by(|a, b| hits[b].s.total_cmp(&hits[a].s).then(a.cmp(b)));
        lists.insert("cover", cover);
        for (name, w, depth) in WEIGHT {
            for (r, mid) in lists.get(name).into_iter().flatten().take(depth).enumerate() {
                if let Some(h) = hits.get_mut(mid) {
                    h.f += w / (30 + r) as f64;
                }
            }
        }
        let mut out: Vec<Hit> = hits.into_values().collect();
        out.sort_by(|a, b| b.f.total_cmp(&a.f).then(b.s.total_cmp(&a.s)).then(b.mid.cmp(&a.mid)));
        Ok(out)
    }

    fn stretch(&self, h: &Hit, n: usize) -> R<String> {
        let t = self.text(h.mid)?;
        let a = floor(&t, (h.start + h.at).saturating_sub(n / 5));
        let b = ceil(&t, a + (n + 200) * 4);
        Ok(format!("{}{}", if a > 0 { "…" } else { "" }, one_line(&t[a..b], n)))
    }

    /// The next n conversation messages of the same session.
    fn next_conversation(&self, after: i64, n: usize) -> R<Vec<(i64, String, String)>> {
        let sql = format!(
            "select i, kind, text from {} where session=(select session from {} where i=?1) and i>?1 and kind in ('user','talk','from') order by i limit ?2",
            self.msg_table(),
            self.msg_table()
        );
        let mut st = self.c.prepare_cached(&sql)?;
        st.query_map(params![after, n as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
    }

    /// The immediately preceding user/conversation message in the same session.
    fn prev_conversation(&self, before: i64) -> R<Option<(i64, String, String)>> {
        let sql = format!(
            "select i, kind, text from {} where session=(select session from {} where i=?1) and i<?1 and kind in ('user','talk','from') order by i desc limit 1",
            self.msg_table(),
            self.msg_table()
        );
        self.c
            .prepare_cached(&sql)?
            .query_row([before], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
    }

    /// A hit: the message whole when it fits, else the stretch round the words.
    fn show(&self, h: &Hit, room: usize, with_before: bool) -> R<String> {
        let t = self.text(h.mid)?;
        let mut out = String::new();
        if with_before
            && h.kind == "talk"
            && let Some((j, k, x)) = self.prev_conversation(h.mid)?
        {
            writeln!(out, "-- before: {j} {k}: {}", one_line(&x, 200)).unwrap();
        }
        let head = format!("{} {} {}", h.mid, h.kind, when(&h.date));
        if t.len() <= room + 150 {
            write!(out, "{head} [whole]\n{}", t.trim()).unwrap();
        } else {
            let b0 = ceil(&t, (h.start + h.at).saturating_sub(room / 4) + room);
            let a = floor(&t, b0.saturating_sub(room));
            let b = ceil(&t, a + room);
            write!(
                out,
                "{head} [part: characters {a}-{b} of {}]\n{}{}{}",
                t.len(),
                if a > 0 { "…" } else { "" },
                t[a..b].trim(),
                if b < t.len() { "…" } else { "" }
            )
            .unwrap();
        }
        let next_n = if with_before && h.kind == "user" { 2 } else { 1 };
        let nexts = self.next_conversation(h.mid, next_n)?;
        for (idx, (j, k, x)) in nexts.iter().enumerate() {
            // If the first follow-up is already an assistant reply, one line is enough;
            // if the user sent two messages in a row, also show the assistant's reply right after.
            if idx == 1 && nexts[0].1 != "user" {
                break;
            }
            write!(out, "\n   then {j} {k}: {}", one_line(x, if idx == 0 && k == "talk" { 240 } else { 180 })).unwrap();
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn query(&self, a: &mut Vec<String>, o: &mut String, allow_phrase_fallback: bool) -> R<(Vec<Term>, Vec<Span>, String, String, Option<Vec<String>>, i64)> {
        let (lo, hi) = self.span(a)?;
        let only = Self::kinds(a);
        let mut notes = vec![];
        let (days, words) = self.named_times(a)?;
        let ts = self.terms(&words, &mut notes, allow_phrase_fallback)?;
        for x in notes {
            writeln!(o, "({x})").unwrap();
        }
        let n_pass = if self.has_conv {
            if self.has_moved {
                self.c.query_row("select max(1, coalesce((select max(id) from p_conv), 0) - (select count(*) from p_conv where mid in (select mid from moved)))", [], |r| r.get(0))?
            } else {
                self.c.query_row("select max(1, coalesce((select max(id) from p_conv), 0))", [], |r| r.get(0))?
            }
        } else {
            self.c
                .query_row("select max(1, coalesce((select max(id) from p), 0) - (select count(*) from p where mid in (select mid from moved)))", [], |r| r.get(0))?
        };
        Ok((ts, days, lo, hi, only, n_pass))
    }

    /// Fast count of strong conversation hits (used for cross-memory hints).
    /// Runs strictly on the original query (no unquoted phrase fallback) and
    /// respects typed filters across `//` clauses.
    pub fn quick_hits(&self, args: &[String]) -> R<usize> {
        let mut parts: Vec<Vec<String>> = vec![vec![]];
        for x in args {
            if x == "//" {
                parts.push(vec![]);
            } else {
                parts.last_mut().unwrap().push(x.clone());
            }
        }
        let mut total = 0;
        for mut a in parts {
            let _ = take(&mut a, "--n");
            flag(&mut a, "--new");
            flag(&mut a, "--old");
            flag(&mut a, "--all");
            let mut sink = String::new();
            let (ts, days, lo, hi, only, n_pass) = self.query(&mut a, &mut sink, false)?;
            if ts.is_empty() || ts.iter().any(|t| t.toks.len() > 1 && t.df == 0) {
                continue;
            }
            let conv_kinds: Vec<String> = only.unwrap_or_else(|| CONVERSATION.iter().map(|s| s.to_string()).collect());
            let conv = self.ranked(&ts, &days, (&lo, &hi), &conv_kinds, Scope::Conv, n_pass)?;
            if conv.is_empty() {
                continue;
            }
            let mut by_df: Vec<usize> = (0..ts.len()).collect();
            by_df.sort_by_key(|&k| if ts[k].df > 0 { ts[k].df } else { i64::MAX });
            let rare: HashSet<usize> = by_df.into_iter().take(2).collect();
            let top = conv.iter().map(|h| h.s).fold(0.0, f64::max);
            total += conv.iter().filter(|h| rare.is_subset(&h.cover) || h.s >= 0.8 * top).count();
        }
        Ok(total)
    }

    /// Detects `acta` / `hippo2` memory-tool calls and their echoed outputs so
    /// `FROM TOOL CALLS AND THEIR OUTPUT` never recycles prior `recall` results.
    fn is_memory_tool_echo(kind: &str, text: &str) -> bool {
        let t = text.trim_start();
        if kind == "tool" {
            let low = t.get(..96).unwrap_or(t).to_lowercase();
            return low.starts_with("acta")
                || low.starts_with("mcp__acta__")
                || low.starts_with("hippo2")
                || low.starts_with("mcp__hippo2__")
                || low.contains("acta recall")
                || low.contains("acta recent")
                || low.contains("acta grep");
        }
        if kind == "result" {
            return t.contains("(a [part] or a one-line match is not the whole message")
                || (t.contains("BEST MATCHES:\n") && t.contains("search terms ("))
                || t.starts_with("Recent sessions (last ");
        }
        false
    }

    /// Removes cross-harness duplicate turns (e.g. `omp` + `agy` mirroring the
    /// same `user`/`talk` turn within 120s) while keeping the higher-ranked copy.
    fn dedup_twins(&self, hits: Vec<Hit>, max_check: usize) -> R<Vec<Hit>> {
        let mut out: Vec<Hit> = Vec::with_capacity(hits.len());
        let mut seen: Vec<(String, i64, String)> = Vec::new();
        for h in hits {
            if out.len() >= max_check {
                out.push(h);
                continue;
            }
            let Ok(text) = self.text(h.mid) else {
                out.push(h);
                continue;
            };
            let fp: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
            let ts = crate::time::epoch_secs(&h.date).unwrap_or(0);
            let dup = seen
                .iter()
                .any(|(k, t0, fp0)| k == &h.kind && (ts - *t0).abs() <= 120 && fp0 == &fp);
            if !dup {
                seen.push((h.kind.clone(), ts, fp));
                out.push(h);
            }
        }
        Ok(out)
    }

    /// Classifies a session as `Worker` (swarm/subagent brief) or `Human` from
    /// its opening user turn (cached per session for the duration of a query).
    fn session_origin(&self, session: &str, cache: &mut HashMap<String, Origin>) -> Origin {
        if let Some(&o) = cache.get(session) {
            return o;
        }
        let sql = format!(
            "select substr(text, 1, 280) from {} where session=? and kind='user' order by i asc limit 1",
            self.msg_table()
        );
        let first: String = self
            .c
            .prepare_cached(&sql)
            .and_then(|mut st| st.query_row([session], |r| r.get(0)).optional())
            .ok()
            .flatten()
            .unwrap_or_default();
        let trimmed = first.trim_start();
        let origin = if trimmed.starts_with("# Mission:")
            || trimmed.starts_with("# Opus Master Brief:")
            || trimmed.starts_with("[Swarm")
            || trimmed.contains("isolated git worktree on branch")
        {
            Origin::Worker
        } else {
            Origin::Human
        };
        cache.insert(session.to_owned(), origin);
        origin
    }

    /// Classifies an individual hit as `Cron`, `Worker`, or `Human` so routine
    /// scheduled-job and swarm-worker traffic can be softly down-ranked without
    /// hiding it when specifically queried.
    fn hit_origin(&self, h: &Hit, cache: &mut HashMap<String, Origin>) -> Origin {
        if h.kind == "user" {
            if self.text(h.mid).is_ok_and(|t| t.trim_start().starts_with("[Scheduled Job:")) {
                return Origin::Cron;
            }
        } else if h.kind == "talk"
            && let Ok(Some((_, k, x))) = self.prev_conversation(h.mid)
            && k == "user"
            && x.trim_start().starts_with("[Scheduled Job:")
        {
            return Origin::Cron;
        }
        self.session_origin(&h.session, cache)
    }

    pub fn recall(&self, args: Vec<String>) -> R<(String, usize)> {
        self.recall_with_opts(args, None, None)
    }

    pub fn recall_budgeted(&self, args: Vec<String>, max_bytes: Option<usize>) -> R<(String, usize)> {
        self.recall_with_opts(args, max_bytes, None)
    }

    pub fn recall_with_opts(
        &self,
        args: Vec<String>,
        max_bytes: Option<usize>,
        boost_sessions: Option<&HashSet<String>>,
    ) -> R<(String, usize)> {
        let mut o = String::new();
        let mut parts: Vec<Vec<String>> = vec![vec![]];
        for x in args {
            if x == "//" {
                parts.push(vec![]);
            } else {
                parts.last_mut().unwrap().push(x);
            }
        }
        let n_parts = parts.len().max(1);
        let several = n_parts > 1;
        let footer = "(a [part] or a one-line match is not the whole message. Open what you rely on before answering: open IDS)\n";
        let clause_budget = max_bytes.map(|b| b.saturating_sub(footer.len() + 180) / n_parts);
        let mut strong_total = 0;
        for (k, part) in parts.into_iter().enumerate() {
            if several {
                writeln!(o, "=== search {}: {}", k + 1, part.join(" ")).unwrap();
            }
            strong_total += self.search(part, &mut o, clause_budget, several, boost_sessions)?;
        }
        o.push_str(footer);
        Ok((o, strong_total))
    }

    fn search(
        &self,
        mut a: Vec<String>,
        o: &mut String,
        budget: Option<usize>,
        several: bool,
        boost_sessions: Option<&HashSet<String>>,
    ) -> R<usize> {
        let start_len = o.len();
        let n: usize = take(&mut a, "--n").and_then(|x| x.parse().ok()).unwrap_or(5);
        let order = if flag(&mut a, "--new") { "new" } else if flag(&mut a, "--old") { "old" } else { "best" };
        let include_all = flag(&mut a, "--all");
        let (ts, days, lo, hi, only, n_pass) = self.query(&mut a, o, true)?;
        if ts.is_empty() {
            o.push_str("recall needs words: recall WORDS\n");
            return Ok(0);
        }
        let conv_kinds: Vec<String> = only.clone().unwrap_or_else(|| CONVERSATION.iter().map(|s| s.to_string()).collect());
        let mut conv = self.ranked(&ts, &days, (&lo, &hi), &conv_kinds, Scope::Conv, n_pass)?;
        // Filter out active in-flight user prompts (last 30s) on normal `best`
        // lookups so `recall` never self-matches the prompt currently being answered.
        if order == "best" {
            let inflight = crate::time::seconds_ago(30);
            conv.retain(|h| !(h.kind == "user" && h.date >= inflight));
        }
        // Softly declutter cron/swarm-worker turns (unless `--all`) and softly
        // boost the caller's active `d2` profile sessions inside one unified DB.
        if order == "best" && (!include_all || boost_sessions.is_some_and(|s| !s.is_empty())) {
            let mut origin_cache: HashMap<String, Origin> = HashMap::new();
            for h in &mut conv {
                if !include_all {
                    match self.hit_origin(h, &mut origin_cache) {
                        Origin::Cron => h.f *= 0.45,
                        Origin::Worker => h.f *= 0.60,
                        Origin::Human => {}
                    }
                }
                if boost_sessions.is_some_and(|s| s.contains(&h.session)) {
                    h.f *= 1.35;
                }
            }
            conv.sort_by(|a, b| b.f.total_cmp(&a.f).then(b.s.total_cmp(&a.s)).then(b.mid.cmp(&a.mid)));
        }
        conv = self.dedup_twins(conv, n + 20)?;

        let mut by_df: Vec<usize> = (0..ts.len()).collect();
        by_df.sort_by_key(|&k| if ts[k].eff_df() > 0 { ts[k].eff_df() } else { i64::MAX });
        let rare: HashSet<usize> = by_df.into_iter().take(2).collect();
        let top = conv.iter().map(|h| h.s).fold(0.0, f64::max);
        let strong: Vec<&Hit> = conv.iter().filter(|h| rare.is_subset(&h.cover) || h.s >= 0.8 * top).collect();

        let all: Vec<String> = CONVERSATION.iter().map(|s| s.to_string()).collect();
        let mut tool = if only.is_some() {
            vec![]
        } else {
            self.ranked(&ts, &days, (&lo, &hi), &all, Scope::Tool { broad: conv.is_empty() || top < 0.35 }, n_pass)?
        };
        if !tool.is_empty() {
            tool.retain(|h| self.text(h.mid).map_or(true, |t| !Self::is_memory_tool_echo(&h.kind, &t)));
        }
        if conv.is_empty() && tool.is_empty() {
            let raws: Vec<&str> = ts.iter().map(|t| t.raw.as_str()).collect();
            let range = if !lo.is_empty() || hi != "~" { format!(" between {} and {}", when(&lo), when(hi.trim_end_matches('~'))) } else { String::new() };
            writeln!(o, "nothing matches any of: {}{range}. Try other words for the same thing.", raws.join(" ")).unwrap();
            return Ok(0);
        }

        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for h in &strong {
            *seen.entry(crate::time::local_day(&h.date)).or_default() += 1;
        }
        let days_line = if seen.is_empty() {
            String::new()
        } else {
            let v: Vec<String> = seen.iter().map(|(d, c)| format!("{d}:{c}")).collect();
            format!("; days, newest last: {}", v[v.len().saturating_sub(16)..].join(" "))
        };
        let counts: Vec<String> = ts.iter().map(|t| format!("{}: {}", t.raw, t.eff_df())).collect();
        writeln!(o, "{} search terms ({} passages). {} strong matches in the conversation{days_line}.", ts.len(), counts.join(", "), strong.len()).unwrap();
        if order != "best" {
            writeln!(o, "STRONG MATCHES, {} first:", if order == "new" { "newest" } else { "oldest" }).unwrap();
            let mut s = strong.clone();
            s.sort_by(|a, b| (&a.date, a.mid).cmp(&(&b.date, b.mid)));
            if order == "new" {
                s.reverse();
            }
            for (idx, h) in s.iter().take(n + 3).enumerate() {
                let room = if budget.is_some() {
                    if idx < 2 { if several { 600 } else { 900 } } else { if several { 320 } else { 480 } }
                } else if idx < 2 {
                    1200
                } else {
                    700
                };
                let chunk = self.show(h, room, idx < 2)?;
                if idx > 0 && budget.is_some_and(|b| o.len() - start_len + chunk.len() + 1 > b) {
                    break;
                }
                writeln!(o, "{chunk}").unwrap();
            }
            return Ok(strong.len());
        }

        // Select BEST MATCHES with per-(session, day) diversity (at most 3 hits per
        // session-day on first pass so one thread doesn't hog all 5 slots while
        // focused sessions can still surface multiple relevant turns).
        let mut best: Vec<&Hit> = Vec::with_capacity(n);
        let mut sess_counts: HashMap<(&str, String), usize> = HashMap::new();
        for h in &conv {
            if best.len() >= n {
                break;
            }
            let day = crate::time::local_day(&h.date);
            let cnt = sess_counts.entry((h.session.as_str(), day)).or_default();
            if *cnt < 3 {
                *cnt += 1;
                best.push(h);
            }
        }
        if best.len() < n {
            let picked: HashSet<i64> = best.iter().map(|h| h.mid).collect();
            for h in &conv {
                if best.len() >= n {
                    break;
                }
                if !picked.contains(&h.mid) {
                    best.push(h);
                }
            }
        }

        let fits = |o: &String, extra: usize| budget.is_none_or(|b| o.len() - start_len + extra <= b);

        if !best.is_empty() {
            o.push_str("BEST MATCHES:\n");
        }
        for (idx, h) in best.iter().enumerate() {
            let room = if budget.is_some() {
                if idx < 2 { if several { 600 } else { 900 } } else { if several { 320 } else { 500 } }
            } else if idx < 2 {
                1400
            } else {
                800
            };
            let chunk = self.show(h, room, idx < 2)?;
            if idx >= 2 && !fits(o, chunk.len() + 1) {
                break;
            }
            writeln!(o, "{chunk}").unwrap();
        }
        let best_ids: HashSet<i64> = best.iter().map(|h| h.mid).collect();
        let mut late: Vec<&Hit> = strong.iter().copied().filter(|h| !best_ids.contains(&h.mid)).collect();
        late.sort_by(|a, b| (&b.date, b.mid).cmp(&(&a.date, a.mid)));
        late.truncate(if budget.is_some() { 2 } else { 3 });
        if !late.is_empty() && fits(o, 220) {
            let mut late_buf = String::from("LATEST MATCHES (newest first; a later message overrides an earlier one):\n");
            let mut added = 0;
            for (idx, h) in late.iter().enumerate() {
                let room = if budget.is_some() {
                    if idx == 0 { if several { 420 } else { 600 } } else { 320 }
                } else if idx == 0 {
                    900
                } else {
                    500
                };
                let chunk = self.show(h, room, idx == 0)?;
                if !fits(o, late_buf.len() + chunk.len() + 1) {
                    break;
                }
                writeln!(late_buf, "{chunk}").unwrap();
                added += 1;
            }
            if added > 0 {
                o.push_str(&late_buf);
            }
        }
        let late_ids: HashSet<i64> = late.iter().map(|h| h.mid).collect();
        let more_cap = if budget.is_some() { 6 } else { 11 };
        let more: Vec<&Hit> = conv.iter().filter(|h| !best_ids.contains(&h.mid) && !late_ids.contains(&h.mid)).take(more_cap).collect();
        if !more.is_empty() && fits(o, 180) {
            let mut more_buf = String::from("MORE MATCHES (one line each):\n");
            let mut added = 0;
            for h in &more {
                let line = format!("{} {} {} | {}\n", h.mid, h.kind, when(&h.date), self.stretch(h, if budget.is_some() { 150 } else { 200 })?);
                if !fits(o, more_buf.len() + line.len()) {
                    break;
                }
                more_buf.push_str(&line);
                added += 1;
            }
            if added > 0 {
                o.push_str(&more_buf);
            }
        }
        let shown: HashSet<i64> = best.iter().chain(&late).chain(&more).map(|h| h.mid).collect();
        if only.is_none() && fits(o, 220) {
            // The user's own short messages lose to long replies on any ranking, and are often what is asked for.
            let mut rare_u: Vec<&Term> = ts.iter().filter(|t| t.df > 0).collect();
            rare_u.sort_by_key(|t| t.df);
            if !rare_u.is_empty() {
                let q = rare_u.iter().take(6).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" OR ");
                let sql = if self.has_conv {
                    let mv = if self.has_moved { "and p_conv.mid not in (select mid from moved) " } else { "" };
                    format!(
                        "select p_conv.id, p_conv.mid, p_conv.start, p_conv.len, p_conv.kind, p_conv.date, p_conv.session \
                         from f_conv join p_conv on p_conv.id=f_conv.rowid \
                         where f_conv match ? and p_conv.date>=? and p_conv.date<? {mv}and p_conv.kind='user' order by bm25(f_conv) limit 15"
                    )
                } else {
                    format!(
                        "select p.id, p.mid, p.start, p.len, m.kind, m.date, m.session \
                         from f join p on p.id=f.rowid join {} as m on m.i=p.mid \
                         where f match ? and m.date>=? and m.date<? and m.kind='user' order by bm25(f) limit 15",
                        self.msg_table()
                    )
                };
                let mut st = self.c.prepare_cached(&sql)?;
                let mut rows = HashMap::new();
                let mut q = st.query(params![q, &lo, &hi])?;
                while let Some(r) = q.next()? {
                    rows.insert(
                        r.get::<_, i64>(0)?,
                        Row { mid: r.get(1)?, start: r.get(2)?, len: r.get(3)?, kind: r.get(4)?, date: r.get(5)?, session: r.get(6)? },
                    );
                }
                let inflight = crate::time::seconds_ago(30);
                let mut own: Vec<Hit> = self
                    .score(&rows, &ts, n_pass)?
                    .into_values()
                    .filter(|h| !shown.contains(&h.mid) && h.date < inflight)
                    .collect();
                own.sort_by(|a, b| b.s.total_cmp(&a.s).then(b.mid.cmp(&a.mid)));
                own = self.dedup_twins(own, 6)?;
                if !own.is_empty() {
                    let mut own_buf = String::from("THE USER'S OWN MESSAGES (one line each):\n");
                    let mut added = 0;
                    for h in own.iter().take(3) {
                        let line = format!("{} {} {} | {}\n", h.mid, h.kind, when(&h.date), self.stretch(h, if budget.is_some() { 180 } else { 260 })?);
                        if !fits(o, own_buf.len() + line.len()) {
                            break;
                        }
                        own_buf.push_str(&line);
                        added += 1;
                    }
                    if added > 0 {
                        o.push_str(&own_buf);
                    }
                }
            }
        }
        if let Some(t0) = tool.first()
            && (best.is_empty() || t0.s >= 0.75 * top)
            && fits(o, 220)
        {
            let mut tool_buf = String::from("FROM TOOL CALLS AND THEIR OUTPUT:\n");
            let mut added = 0;
            for h in tool.iter().take(if best.is_empty() { 5 } else { 2 }) {
                let chunk = self.show(h, if budget.is_some() { 340 } else { 500 }, false)?;
                if !fits(o, tool_buf.len() + chunk.len() + 1) {
                    break;
                }
                writeln!(tool_buf, "{chunk}").unwrap();
                added += 1;
            }
            if added > 0 {
                o.push_str(&tool_buf);
            }
        }
        Ok(strong.len())
    }

    pub fn timeline(&self, mut a: Vec<String>) -> R<String> {
        let mut o = String::new();
        let (ts, days, lo, hi, only, n_pass) = self.query(&mut a, &mut o, true)?;
        if ts.is_empty() {
            return Ok(o + "timeline needs words: timeline WORDS\n");
        }
        let kinds = only.unwrap_or_else(|| CONVERSATION.iter().map(|s| s.to_string()).collect());
        let pool = self.ranked(&ts, &days, (&lo, &hi), &kinds, Scope::Conv, n_pass)?;
        if pool.is_empty() {
            return Ok(o + "nothing matches in the conversation; try recall\n");
        }
        let top = pool.iter().map(|h| h.s).fold(0.0, f64::max);
        let mut by: BTreeMap<String, (usize, &Hit)> = BTreeMap::new();
        for h in pool.iter().filter(|h| h.s >= 0.6 * top) {
            let d = by.entry(crate::time::local_day(&h.date)).or_insert((0, h));
            d.0 += 1;
            if h.s > d.1.s {
                d.1 = h;
            }
        }
        let mut ds: Vec<&String> = by.keys().collect();
        if ds.len() > 40 {
            writeln!(o, "({} days; the 40 newest shown: narrow with --from/--to)", ds.len()).unwrap();
            ds = ds[ds.len() - 40..].to_vec();
        }
        for d in ds {
            let (n, h) = by[d];
            writeln!(o, "{d} {n:3} | {} {} {}: {}", h.mid, h.kind, when(&h.date).get(11..).unwrap_or(""), self.stretch(h, 230)?).unwrap();
        }
        Ok(o)
    }

    /// Compact map of the most recent sessions (instant orientation in ~2ms).
    pub fn recent(&self, hours: i64, limit: usize) -> R<String> {
        let limit = limit.clamp(1, 40);
        let cutoff = if hours > 0 { crate::time::hours_ago(hours) } else { String::new() };
        let tbl = self.msg_table();

        // Fast index scan on `p_conv_date` (or `msg_date`) to discover the newest distinct sessions.
        let mut sessions: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        if self.has_conv {
            let mv = if self.has_moved { "and mid not in (select mid from moved) " } else { "" };
            let sql = format!("select session from p_conv where date>=? {mv}order by date desc, id desc limit 4000");
            let mut st = self.c.prepare_cached(&sql)?;
            let mut q = st.query([&cutoff])?;
            while let Some(r) = q.next()? {
                let s: String = r.get(0)?;
                if seen.insert(s.clone()) {
                    sessions.push(s);
                    if sessions.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            let sql = format!("select session from {tbl} where date>=? and kind in ('user','talk','from') order by date desc, i desc limit 4000");
            let mut st = self.c.prepare_cached(&sql)?;
            let mut q = st.query([&cutoff])?;
            while let Some(r) = q.next()? {
                let s: String = r.get(0)?;
                if seen.insert(s.clone()) {
                    sessions.push(s);
                    if sessions.len() >= limit {
                        break;
                    }
                }
            }
        }

        if sessions.is_empty() {
            return Ok(if hours > 0 { format!("no sessions in the last {hours} hours\n") } else { "no sessions yet\n".into() });
        }

        let mut st_meta = self.c.prepare_cached(&format!(
            "select harness, count(*), min(i), max(i), min(date), max(date) from {tbl} where session=? and kind in ('user','talk','from')"
        ))?;
        let mut st_first = self.c.prepare_cached(&format!(
            "select i, text from {tbl} where session=? and kind='user' order by i asc limit 6"
        ))?;
        let mut st_last = self.c.prepare_cached(&format!(
            "select i, kind, text from {tbl} where session=? and kind in ('user','talk') order by i desc limit 1"
        ))?;

        let mut o = String::new();
        if hours > 0 {
            writeln!(o, "Recent sessions (last {hours}h, newest {}):", sessions.len()).unwrap();
        } else {
            writeln!(o, "Recent sessions (newest {}):", sessions.len()).unwrap();
        }
        for s in &sessions {
            let Ok((harness, cnt, min_i, max_i, min_d, max_d)): R<(String, i64, i64, i64, String, String)> =
                st_meta.query_row([s], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            else {
                continue;
            };
            let start_t = when(&min_d);
            let end_t = when(&max_d);
            let span = if start_t.get(..10) == end_t.get(..10) {
                format!("{start_t}..{}", end_t.get(11..).unwrap_or(&end_t))
            } else {
                format!("{start_t}..{end_t}")
            };
            writeln!(o, "{span} | {harness} | {cnt} msgs ({min_i}..{max_i})").unwrap();
            let first_rows: Vec<(i64, String)> = st_first
                .query_map([s], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(Result::ok)
                .collect();
            let first = first_rows
                .iter()
                .find(|(_, t)| !t.trim_start().starts_with('/'))
                .or_else(|| first_rows.first())
                .cloned();
            let last: Option<(i64, String, String)> = st_last.query_row([s], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((fi, ft)) = &first {
                writeln!(o, "  start ({fi}): {}", one_line(ft, 180)).unwrap();
            }
            if let Some((li, lk, lt)) = &last
                && first.as_ref().is_none_or(|(fi, _)| fi != li)
            {
                writeln!(o, "  last  ({li} {lk}): {}", one_line(lt, 180)).unwrap();
            }
        }
        o.push_str("(use open IDS or around ID to inspect any session)\n");
        Ok(o)
    }

    /// Messages whole, each with the message before it and the three after.
    pub fn open(&self, ids: &[i64], at: usize) -> R<String> {
        let mut o = String::new();
        if ids.is_empty() {
            return Ok("open needs message ids: open ID [ID ...]\n".into());
        }
        let tbl = self.msg_table();
        for &i in ids {
            let r: Option<(String, String, String)> = self
                .c
                .query_row(&format!("select kind, date, text from {tbl} where i=?"), [i], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((k, d, t)) = r else {
                writeln!(o, "{i}: no such message").unwrap();
                continue;
            };
            if let Some((j, k2, x)) = self.prev_conversation(i)? {
                writeln!(o, "-- before: {j} {k2}: {}", one_line(&x, 240)).unwrap();
            }
            let a = floor(&t, at);
            let b = ceil(&t, a + 12000);
            writeln!(o, "{i} {k} {} [whole]\n{}", when(&d), &t[a..b]).unwrap();
            if b < t.len() {
                writeln!(o, "…[{} more characters: open {i} with at={b}]", t.len() - b).unwrap();
            }
            // A reply is often amended by the very next messages.
            for (j, k2, x) in self.next_conversation(i, 3)? {
                writeln!(o, "-- then: {j} {k2}: {}", one_line(&x, 400)).unwrap();
            }
        }
        Ok(o)
    }

    /// A one-line skim of the k messages either side of a message in its own
    /// session, tool traffic included.
    pub fn around(&self, id: i64, k: usize) -> R<String> {
        let k = k.min(30) as i64;
        let tbl = self.msg_table();
        let mut st = self.c.prepare(&format!(
            "select * from (select i, kind, date, text from {tbl} where session=(select session from {tbl} where i=?1) and i<?1 order by i desc limit ?2)
             union all select * from (select i, kind, date, text from {tbl} where session=(select session from {tbl} where i=?1) and i>=?1 order by i limit ?2+1)
             order by 1"
        ))?;
        let mut o = String::new();
        let mut q = st.query(params![id, k])?;
        while let Some(r) = q.next()? {
            let (j, kind, d, t): (i64, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            writeln!(o, "{j} {kind} {} | {}", when(&d), one_line(&t, 220)).unwrap();
        }
        if o.is_empty() {
            return Ok(format!("{id}: no such message\n"));
        }
        o.push_str("(a skim shows the start of each message; open ID shows one whole)\n");
        Ok(o)
    }

    pub fn day(&self, date: &str, page: usize, every: bool) -> R<String> {
        if !DATE.is_match(date) {
            return Ok("day needs a date: day 2026-10-09\n".into());
        }
        let mut o = String::new();
        let Some((lo, hi)) = crate::time::day_range(date) else {
            return Ok(format!("{date} is not a date\n"));
        };
        let tbl = self.msg_table();
        let mut st = self.c.prepare(&format!("select i, kind, date, text from {tbl} where date>=? and date<? order by date, i"))?;
        let rows: Vec<(i64, String, String, String)> = st
            .query_map(params![lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
            .filter_map(Result::ok)
            .filter(|r| every || CONVERSATION.contains(&r.1.as_str()))
            .collect();
        let page = page.max(1);
        for (i, k, d, t) in rows.iter().skip((page - 1) * 120).take(120) {
            writeln!(o, "{i} {k} {} | {}", when(d).get(11..).unwrap_or(""), one_line(t, 200)).unwrap();
        }
        writeln!(o, "({} messages on {date}; page {page} of {}: page=N)", rows.len(), rows.len().div_ceil(120).max(1)).unwrap();
        Ok(o)
    }

    /// Messages matching a regular expression, newest first, conversation and
    /// tool traffic apart. Uses FTS5 prefiltering whenever the regex has a
    /// safe required literal token so identifier/phrase greps finish in <10ms.
    pub fn grep(&self, mut a: Vec<String>) -> R<String> {
        let (lo, hi) = self.span(&mut a)?;
        let only = Self::kinds(&mut a);
        let n: usize = take(&mut a, "--n").and_then(|x| x.parse().ok()).unwrap_or(12);
        let pat = a.join(" ");
        let r = match Regex::new(&format!("(?i){pat}")) {
            Ok(r) => r,
            Err(e) => return Ok(format!("not a regular expression ({e}); use recall for words\n")),
        };

        let mut conv: Vec<String> = vec![];
        let mut tool: Vec<String> = vec![];
        let mut scanned_conv = true;
        let mut scanned_tool = true;
        let tbl = self.msg_table();

        let format_hit = |id: i64, k: &str, d: &str, t: &str, m: regex::Match| -> String {
            let s = floor(t, m.start().saturating_sub(150));
            let e = ceil(t, m.end() + 250);
            format!("{id} {k} {} | {}{}", when(d), if s > 0 { "…" } else { "" }, one_line(&t[s..e], 400))
        };

        let used_prefilter = if let Some((fts_query, fallback_on_empty)) = self.grep_fts_prefilter(&pat)? {
            // Fast FTS5 path: narrow to matching passages, then verify exact regex newest-first.
            let mv = if self.has_moved { "and p.mid not in (select mid from moved) " } else { "" };
            let mv_c = if self.has_moved { "and p_conv.mid not in (select mid from moved) " } else { "" };

            let want_conv = only.as_ref().is_none_or(|ks| ks.iter().any(|k| CONVERSATION.contains(&k.as_str())));
            let want_tool = only.as_ref().is_none_or(|ks| ks.iter().any(|k| !CONVERSATION.contains(&k.as_str())));

            if want_conv && self.has_conv && only.is_none() {
                let sql = format!(
                    "select distinct m.i, m.kind, m.date, m.text \
                     from f_conv join p_conv on p_conv.id=f_conv.rowid join {tbl} as m on m.i=p_conv.mid \
                     where f_conv match ? and p_conv.date>=? and p_conv.date<? {mv_c}order by p_conv.date desc, p_conv.mid desc"
                );
                let mut st = self.c.prepare(&sql)?;
                let mut q = st.query(params![&fts_query, &lo, &hi])?;
                while let Some(row) = q.next()? {
                    if conv.len() >= n {
                        scanned_conv = false;
                        break;
                    }
                    let t: String = row.get(3)?;
                    if let Some(m) = r.find(&t) {
                        conv.push(format_hit(row.get(0)?, &row.get::<_, String>(1)?, &row.get::<_, String>(2)?, &t, m));
                    }
                }
            }

            if want_tool || !self.has_conv || only.is_some() {
                let (kind_sql, mut args): (String, Vec<Sql>) = if let Some(ref kinds) = only {
                    let mut a = vec![Sql::Text(fts_query.clone()), Sql::Text(lo.clone()), Sql::Text(hi.clone())];
                    a.extend(kinds.iter().cloned().map(Sql::Text));
                    (format!("and m.kind in ({}) ", in_list(kinds.len())), a)
                } else if self.has_conv {
                    (
                        "and m.kind not in ('user','talk','from') ".to_owned(),
                        vec![Sql::Text(fts_query.clone()), Sql::Text(lo.clone()), Sql::Text(hi.clone())],
                    )
                } else {
                    (String::new(), vec![Sql::Text(fts_query.clone()), Sql::Text(lo.clone()), Sql::Text(hi.clone())])
                };
                let sql = format!(
                    "select distinct m.i, m.kind, m.date, m.text \
                     from f join p on p.id=f.rowid join {tbl} as m on m.i=p.mid \
                     where f match ? and m.date>=? and m.date<? {mv}{kind_sql}order by m.date desc, m.i desc"
                );
                let mut st = self.c.prepare(&sql)?;
                let mut q = st.query(params_from_iter(args.drain(..)))?;
                while let Some(row) = q.next()? {
                    let k: String = row.get(1)?;
                    let is_conv = only.is_some() || CONVERSATION.contains(&k.as_str());
                    if is_conv && self.has_conv && only.is_none() {
                        continue;
                    }
                    if (is_conv && conv.len() >= n) || (!is_conv && tool.len() >= n) {
                        if is_conv {
                            scanned_conv = false;
                        } else {
                            scanned_tool = false;
                        }
                        if (conv.len() >= n || !want_conv) && (tool.len() >= n || !want_tool) {
                            break;
                        }
                        continue;
                    }
                    let t: String = row.get(3)?;
                    if let Some(m) = r.find(&t) {
                        let line = format_hit(row.get(0)?, &k, &row.get::<_, String>(2)?, &t, m);
                        if is_conv { conv.push(line) } else { tool.push(line) }
                    }
                }
            }
            !(fallback_on_empty && conv.is_empty() && tool.is_empty())
        } else {
            false
        };

        if !used_prefilter {
            // General regex fallback (alternations, character classes, wildcards, or unindexed mid-word substrings).
            let (sql, args) = if let Some(ref kinds) = only {
                let sql = format!("select i, kind, date, text from {tbl} where date>=? and date<? and kind in ({}) order by date desc, i desc", in_list(kinds.len()));
                let mut args: Vec<Sql> = vec![Sql::Text(lo), Sql::Text(hi)];
                args.extend(kinds.iter().cloned().map(Sql::Text));
                (sql, args)
            } else {
                (format!("select i, kind, date, text from {tbl} where date>=? and date<? order by date desc, i desc"), vec![Sql::Text(lo), Sql::Text(hi)])
            };
            let mut st = self.c.prepare(&sql)?;
            let mut q = st.query(params_from_iter(args))?;
            while let Some(row) = q.next()? {
                if conv.len() >= n && (only.is_some() || tool.len() >= n) {
                    scanned_conv = false;
                    scanned_tool = false;
                    break;
                }
                let k: String = row.get(1)?;
                let is_conv = only.is_some() || CONVERSATION.contains(&k.as_str());
                if (is_conv && conv.len() >= n) || (!is_conv && tool.len() >= n) {
                    continue;
                }
                let t: String = row.get(3)?;
                if let Some(m) = r.find(&t) {
                    let line = format_hit(row.get(0)?, &k, &row.get::<_, String>(2)?, &t, m);
                    if is_conv { conv.push(line) } else { tool.push(line) }
                    if conv.len() >= n && (only.is_some() || tool.len() >= n) {
                        if q.next()?.is_some() {
                            scanned_conv = false;
                            scanned_tool = false;
                        }
                        break;
                    }
                }
            }
        }

        let mut o = String::new();
        for (name, hs, scanned) in [("conversation", &conv, scanned_conv), ("tool calls and output", &tool, scanned_tool)] {
            if hs.is_empty() {
                continue;
            }
            writeln!(o, "/{pat}/ in {name}: newest {}{}:", hs.len(), if scanned { "" } else { " (there may be more: narrow with from/to)" }).unwrap();
            for l in hs.iter() {
                writeln!(o, "{l}").unwrap();
            }
        }
        if conv.is_empty() && tool.is_empty() {
            writeln!(o, "/{pat}/ matches nothing").unwrap();
        }
        Ok(o)
    }

    /// Returns `(fts_query, fallback_on_empty)` for plain literal/identifier regexes
    /// (e.g. `LoadCredential`, `frigate-mqtt-ws`, `OOMScoreAdjust`, `100.64.0.1`).
    /// For single unanchored tokens that might match mid-word substrings in tool
    /// output (outside `v`), sets `fallback_on_empty = true` so misses never drop results.
    fn grep_fts_prefilter(&self, pat: &str) -> R<Option<(String, bool)>> {
        let pat = pat.trim();
        let word_start = pat.starts_with(r"\b");
        // Only accelerate patterns made of literal characters (no regex metacharacters except escaped dots/dashes/slashes or \b).
        let cleaned = pat.replace(r"\.", ".").replace(r"\-", "-").replace(r"\/", "/").replace(r"\b", "");
        if cleaned.is_empty() || cleaned.bytes().any(|b| matches!(b, b'|' | b'*' | b'+' | b'?' | b'[' | b']' | b'(' | b')' | b'{' | b'}' | b'^' | b'$' | b'\\')) {
            return Ok(None);
        }
        let toks: Vec<String> = TOKEN.find_iter(&cleaned.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
        if toks.is_empty() || toks.iter().all(|t| t.len() < 3) {
            return Ok(None);
        }
        if toks.len() >= 2 {
            return Ok(Some((format!("\"{}\"", toks.join(" ")), false)));
        }
        let w = &toks[0];
        if w.len() < 4 {
            return Ok(None);
        }
        // Single token: expand via trigrams in `v` so substring matches (e.g. `Credential` -> `loadcredential`) are fast.
        if w.bytes().all(|b| b.is_ascii_alphabetic()) {
            let gs: Vec<String> = grams(w).into_iter().filter(|g| !g.contains('^') && !g.contains('$')).collect();
            if gs.is_empty() {
                return Ok(None);
            }
            let sql = format!(
                "select word from g where gram in ({}) group by word having count(*)={}",
                in_list(gs.len()),
                gs.len()
            );
            let mut st = self.c.prepare_cached(&sql)?;
            let mut words: Vec<String> = st
                .query_map(params_from_iter(gs), |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .filter(|cand| cand.contains(w.as_str()))
                .collect();
            if !words.iter().any(|x| x == w) {
                words.push(w.clone());
            }
            if words.len() > 40 {
                return Ok(None);
            }
            let expr = words.into_iter().map(|x| format!("\"{x}\"*")).collect::<Vec<_>>().join(" OR ");
            return Ok(Some((expr, !word_start)));
        }
        // Alphanumeric identifier with digits or underscores (e.g. `0b63acbe`, `sha256`, `proxy_http_version`): prefix match.
        Ok(Some((format!("\"{w}\"*"), !word_start)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Message, Writer};

    #[test]
    fn conv_index_recent_named_months_and_fast_grep_work() {
        let dir = std::env::temp_dir().join(format!("acta-search-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("testmem.db");

        let mut w = Writer::open_path(&db).unwrap();
        let add = |w: &mut Writer, uid: &str, sess: &str, kind: &'static str, date: &str, text: &str| {
            w.add("box", &Message { uid: uid.into(), harness: "agy", session: sess.into(), kind, date: date.into(), text: text.into() }).unwrap();
        };
        add(&mut w, "1", "s1", "user", "2026-08-15T14:00:00", "Check LoadCredential for tern-remote service");
        add(&mut w, "2", "s1", "talk", "2026-08-15T14:00:05", "We switched tern-remote to LoadCredential and frigate-mqtt-ws");
        add(&mut w, "3", "s2", "user", "2026-12-21T20:00:00", "How fast is hob camera zoom now?");
        add(&mut w, "4", "s2", "talk", "2026-12-21T20:00:10", "Hob PTZ dropped from 50ms to 0.3ms with persistent WebSocket.");
        w.commit().unwrap();
        drop(w);

        let ro = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert!(has_conv_index(&ro));
        let mem = Memory::new(&ro, true);

        // Named month ("mid-August") resolves to time span and finds the August session.
        let (out, strong) = mem.recall(split_args("mid-August LoadCredential")).unwrap();
        assert!(strong >= 1, "{out}");
        assert!(out.contains("tern-remote"), "{out}");

        // FTS-accelerated grep finds exact hyphenated token AND mid-word substring ("Credential").
        let g1 = mem.grep(vec!["frigate-mqtt-ws".into()]).unwrap();
        assert!(g1.contains("frigate-mqtt-ws"), "{g1}");
        let g2 = mem.grep(vec!["Credential".into()]).unwrap();
        assert!(g2.contains("LoadCredential"), "{g2}");

        // Recent returns newest session first with start & last summaries.
        let rec = mem.recent(0, 5).unwrap();
        assert!(rec.contains("How fast is hob camera zoom now?"), "{rec}");
        assert!(rec.contains("Check LoadCredential"), "{rec}");

        // Apostrophes inside words must not swallow the rest of the query as a quoted phrase.
        assert_eq!(
            split_args("Libri's web search wasn't 'hardcoded before'"),
            vec!["Libri's", "web", "search", "wasn't", "hardcoded before"]
        );
        let (out2, strong2) = mem.recall(split_args("Hob's persistent WebSocket")).unwrap();
        assert!(strong2 >= 1, "{out2}");
        assert!(out2.contains("0.3ms"), "{out2}");

        // Self-healing ensure_conv_index backfills tail conversation rows written directly to `msg`.
        drop(ro);
        {
            let raw = Connection::open(&db).unwrap();
            raw.execute(
                "insert into msg(uid, host, harness, session, kind, date, text) values(?,?,?,?,?,?,?)",
                params!["box:agy:s3:5", "box", "agy", "s3", "user", "2026-12-22T01:00:00", "Verify self-healing tail backfill xylophone"],
            )
            .unwrap();
        }
        let w2 = Writer::open_path(&db).unwrap();
        drop(w2);
        let ro2 = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let (out3, strong3) = Memory::new(&ro2, true).recall(split_args("xylophone")).unwrap();
        assert!(strong3 >= 1, "{out3}");
        assert!(out3.contains("self-healing tail backfill"), "{out3}");

        drop(ro2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_twins_tool_echo_budget_and_exact_quick_hits() {
        let dir = std::env::temp_dir().join(format!("acta-search-fixes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("testmem.db");

        let mut w = Writer::open_path(&db).unwrap();
        let add = |w: &mut Writer, uid: &str, harness: &'static str, sess: &str, kind: &'static str, date: &str, text: &str| {
            w.add("box", &Message { uid: uid.into(), harness, session: sess.into(), kind, date: date.into(), text: text.into() }).unwrap();
        };
        // Twin omp + agy turn within 3s: should dedup to 1 hit.
        add(&mut w, "t1", "omp", "s_omp", "talk", "2026-12-28T10:00:00", "Switched neon street shader to crisp albedo.");
        add(&mut w, "t2", "agy", "s_agy", "talk", "2026-12-28T10:00:02", "Switched neon street shader to crisp albedo.");
        // Prior acta tool call and recall output echo: must be filtered out of tool results.
        add(&mut w, "e1", "agy", "s_agy", "tool", "2026-12-28T10:05:00", r#"acta.recall {"query":"neon street"}"#);
        add(
            &mut w,
            "e2",
            "agy",
            "s_agy",
            "result",
            "2026-12-28T10:05:01",
            "1 search terms (street: 2 passages).\nBEST MATCHES:\n1 talk | neon street\n(a [part] or a one-line match is not the whole message. Open what you rely on before answering: open IDS)\n",
        );
        // Many long messages to verify byte budget enforcement.
        for k in 0..10 {
            let body = format!("neon street budget test entry {k} {}", "lorem ipsum dolor sit amet ".repeat(60));
            add(&mut w, &format!("b{k}"), "agy", &format!("sb{k}"), "talk", &format!("2026-12-20T10:{k:02}:00"), &body);
        }
        w.commit().unwrap();
        drop(w);

        let ro = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mem = Memory::new(&ro, false);

        // Twin dedup: exact sentence appears once in BEST MATCHES, not twice.
        let (out, _) = mem.recall_budgeted(split_args("crisp albedo"), Some(8_400)).unwrap();
        assert_eq!(out.matches("Switched neon street shader to crisp albedo.").count(), 1, "{out}");
        assert!(!out.contains("FROM TOOL CALLS AND THEIR OUTPUT"), "{out}");

        // Exact-phrase quick_hits must NOT fall back to unquoted "street".
        assert_eq!(mem.quick_hits(&split_args("\"like this street\"")).unwrap(), 0);
        assert!(mem.quick_hits(&split_args("\"neon street\"")).unwrap() >= 1);

        // Budget enforcement keeps multi-query output well under 8.5 KB.
        let (budgeted, _) = mem
            .recall_budgeted(split_args("neon street // budget test // lorem ipsum"), Some(8_400))
            .unwrap();
        assert!(budgeted.len() <= 8_500, "budgeted output was {} bytes", budgeted.len());

        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origin_declutter_and_soft_profile_boost_work() {
        let dir = std::env::temp_dir().join(format!("acta-origin-boost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("testmem.db");

        let mut w = Writer::open_path(&db).unwrap();
        let add = |w: &mut Writer, uid: &str, sess: &str, kind: &'static str, date: &str, text: &str| {
            w.add("box", &Message { uid: uid.into(), harness: "agy", session: sess.into(), kind, date: date.into(), text: text.into() }).unwrap();
        };
        // Cron turn mentioning "quasar"
        add(&mut w, "c1", "s_cron", "user", "2026-12-28T04:00:00", "[Scheduled Job: nightly] check quasar status");
        add(&mut w, "c2", "s_cron", "talk", "2026-12-28T04:00:05", "quasar status is green on nightly cron");
        // Swarm worker session mentioning "quasar"
        add(&mut w, "w1", "s_work", "user", "2026-12-28T05:00:00", "# Mission: quasar_fix\nYou are working in an isolated git worktree on branch `swarm/quasar`.");
        add(&mut w, "w2", "s_work", "talk", "2026-12-28T05:01:00", "quasar worker finished refactor");
        // Human turns in two different profiles mentioning "quasar"
        add(&mut w, "h1", "s_other", "talk", "2026-12-28T06:00:00", "quasar decision in other profile");
        add(&mut w, "h2", "s_mine", "talk", "2026-12-28T06:00:01", "quasar decision in my active profile");
        w.commit().unwrap();
        drop(w);

        let ro = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mem = Memory::new(&ro, false);
        let boost: HashSet<String> = ["s_mine".to_owned()].into_iter().collect();
        let (out, _) = mem.recall_with_opts(split_args("quasar"), Some(8_400), Some(&boost)).unwrap();
        let pos_mine = out.find("quasar decision in my active profile").unwrap();
        let pos_other = out.find("quasar decision in other profile").unwrap();
        let pos_cron = out.find("quasar status is green on nightly cron").unwrap();
        assert!(pos_mine < pos_other, "active profile should rank first:\n{out}");
        assert!(pos_other < pos_cron, "human turn should outrank cron turn:\n{out}");

        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
