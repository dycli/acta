//! The read-only tools, ported from the Fable prototype (hippo-climb a7297f8,
//! mem.py): recall, open, around, timeline, day, grep. Each takes words and
//! options as the prototype's command line did and returns the text shown.

use crate::store::{CONVERSATION, ceil, floor};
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
thing things didn't don't actually really ever yet latest currently current exactly"
        .split_whitespace()
        .collect()
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());
static HEXID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{6,40}$").unwrap());
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d\d-\d\d$").unwrap());
static PIECE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)"|([^"\s][^"]*)"#).unwrap());
const MONTHS: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

/// Split a line into arguments as a shell would for plain and quoted words.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => {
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

/// One search term: a word (stemmed), an exact phrase, or an id prefix,
/// with any other spellings it also matches.
pub struct Term {
    pub raw: String,
    pub toks: Vec<String>,
    forms: Vec<(String, String)>,
    pub fts: String,
    pub rx: Regex,
    pub df: i64,
}

impl Term {
    pub fn new(c: &Connection, raw: &str) -> R<Term> {
        let toks = TOKEN.find_iter(&raw.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
        let mut t = Term { raw: raw.to_owned(), toks, forms: vec![], fts: String::new(), rx: Regex::new("^$").unwrap(), df: 0 };
        t.also(c, raw)?;
        Ok(t)
    }

    /// Add a spelling: the term matches any of its spellings.
    pub fn also(&mut self, c: &Connection, raw: &str) -> R<()> {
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
        self.df = c.query_row("select count(*) from f join p on p.id=f.rowid where f match ? and p.mid not in (select mid from moved)", [&self.fts], |r| r.get(0))?;
        Ok(())
    }

    fn exact(&self) -> bool {
        self.toks.len() > 1 || self.fts.contains('*') || self.raw.bytes().any(|b| b.is_ascii_digit())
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
    cover: HashSet<usize>,
}

struct Row {
    mid: i64,
    start: i64,
    len: i64,
    kind: String,
    date: String,
}

pub struct Memory<'a> {
    pub c: &'a Connection,
    pub spell: bool,
}

impl Memory<'_> {
    fn text(&self, mid: i64) -> R<String> {
        self.c.query_row("select text from m where i=?", [mid], |r| r.get(0))
    }

    /// A local day or a message id as a bound on stored times: the start of
    /// the day or message, or (for an end) just past it. Ids are not in time
    /// order across sessions, so every range is a range of times.
    fn bound(&self, x: Option<String>, end: bool) -> R<Option<String>> {
        let Some(x) = x else { return Ok(None) };
        if let Ok(n) = x.parse::<i64>() {
            let d: Option<String> = self.c.query_row("select date from m where i=?", [n], |r| r.get(0)).optional()?;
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

    /// Days the words name ("October 9", "Oct 9", 2026-10-09) as time ranges
    /// that hold messages, and the other words. A day without a year is that
    /// day in any year the memory spans.
    fn named_days(&self, words: &[String]) -> R<(Vec<Span>, Vec<String>)> {
        let (mut out, mut keep) = (vec![], vec![]);
        let day = Regex::new(r"^(\d{1,2})(st|nd|rd|th)?$").unwrap();
        let years: (Option<String>, Option<String>) = self.c.query_row("select min(date), max(date) from m", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let year = |d: Option<String>| d.and_then(|d| d.get(..4)?.parse::<i32>().ok());
        let (y0, y1) = (year(years.0).unwrap_or(0), year(years.1).unwrap_or(-1));
        let mut ids = |md: String| -> R<()> {
            for y in y0..=y1 {
                if let Some((a, b)) = crate::time::day_range(&format!("{y:04}-{md}")) {
                    let any: Option<i64> = self.c.query_row("select 1 from m where date>=? and date<? limit 1", [&a, &b], |r| r.get(0)).optional()?;
                    if any.is_some() {
                        out.push((a, b));
                    }
                }
            }
            Ok(())
        };
        let mut k = 0;
        while k < words.len() {
            let w = words[k].to_lowercase();
            let w = w.trim_matches(|c| c == '.' || c == ',');
            let nxt = words.get(k + 1).map(|x| x.trim_matches(|c| c == '.' || c == ',')).unwrap_or("");
            let mo = MONTHS.iter().position(|m| w == *m || (w.len() == 3 && m.starts_with(w) && w != "may"));
            if let (Some(mo), Some(d)) = (mo, day.captures(nxt)) {
                ids(format!("{:02}-{:02}", mo + 1, d[1].parse::<u32>().unwrap()))?;
                k += 2;
                continue;
            }
            if DATE.is_match(w) {
                ids(w[5..].to_owned())?;
                k += 1;
                continue;
            }
            keep.push(words[k].clone());
            k += 1;
        }
        Ok((out, keep))
    }

    fn terms(&self, words: &[String], notes: &mut Vec<String>) -> R<Vec<Term>> {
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
                    let piece = piece.trim().trim_matches(|c| ".,;:?!()[]'".contains(c)).to_owned();
                    let toks: Vec<String> = TOKEN.find_iter(&piece.to_lowercase()).map(|m| m.as_str().to_owned()).collect();
                    let key = piece.to_lowercase();
                    if toks.is_empty() || (toks.len() == 1 && STOP.contains(toks[0].as_str())) || seen.contains(&key) {
                        continue;
                    }
                    seen.insert(key);
                    let t = Term::new(self.c, &piece)?;
                    if t.df == 0 && toks.len() > 1 && piece.contains(' ') {
                        notes.push(format!("the exact phrase '{piece}' occurs nowhere; searched its words instead"));
                        for x in toks {
                            if !STOP.contains(x.as_str()) && seen.insert(x.clone()) {
                                out.push(Term::new(self.c, &x)?);
                            }
                        }
                        continue;
                    }
                    out.push(t);
                }
            }
        }
        if self.spell {
            crate::spell::repair(self.c, &mut out, &mut seen, notes)?;
        }
        Ok(out)
    }

    /// Passages worth ranking, and the ranked lists of messages they come from.
    fn gather(&self, ts: &[Term], days: &[Span], (lo, hi): (&str, &str), kinds: &[String], tool: bool) -> R<(HashMap<i64, Row>, Lists)> {
        let live: Vec<&Term> = ts.iter().filter(|t| t.df > 0).collect();
        let mut rows: HashMap<i64, Row> = HashMap::new();
        let mut lists: Lists = HashMap::new();
        if live.is_empty() {
            return Ok((rows, lists));
        }
        let base = format!(
            "select p.id, p.mid, p.start, p.len, m.kind, m.date from f join p on p.id=f.rowid join m on m.i=p.mid where f match ? and m.date>=? and m.date<? and m.kind {}in ({}) ",
            if tool { "not " } else { "" },
            in_list(kinds.len())
        );
        let mut run = |name: &'static str, q: &str, order: &str, n: usize, a: &str, b: &str| -> R<()> {
            let mut st = self.c.prepare_cached(&format!("{base}order by {order} limit {n}"))?;
            let mut args: Vec<Sql> = vec![Sql::Text(q.to_owned()), Sql::Text(a.to_owned()), Sql::Text(b.to_owned())];
            args.extend(kinds.iter().map(|k| Sql::Text(k.clone())));
            let got = lists.entry(name).or_default();
            let mut q = st.query(params_from_iter(args))?;
            while let Some(r) = q.next()? {
                let mid: i64 = r.get(1)?;
                rows.entry(r.get(0)?).or_insert(Row { mid, start: r.get(2)?, len: r.get(3)?, kind: r.get(4)?, date: r.get(5)? });
                if !got.contains(&mid) {
                    got.push(mid);
                }
            }
            Ok(())
        };
        let any_word = live.iter().map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" OR ");
        run("bm25", &any_word, "bm25(f)", if tool { 80 } else { 300 }, lo, hi)?;
        let mut rare = live.clone();
        rare.sort_by_key(|t| t.df);
        let both = rare.iter().take(2).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" AND ");
        if live.len() > 1 {
            run("pool", &both, "bm25(f)", if tool { 30 } else { 60 }, lo, hi)?;
        }
        run("new", &both, "m.date desc, p.id desc", if tool { 20 } else { 40 }, lo, hi)?;
        for t in live.iter().filter(|t| t.exact()).take(5) {
            run("exact", &t.fts, "bm25(f)", 8, lo, hi)?;
            run("exact", &t.fts, "m.date desc, p.id desc", 6, lo, hi)?;
        }
        for (a, b) in days.iter().take(2) {
            run("day", &any_word, "bm25(f)", 30, lo.max(a.as_str()), hi.min(b.as_str()))?;
        }
        Ok((rows, lists))
    }

    /// Per message, its best passage: rare words count for more than common
    /// ones, words found close together for more than words scattered.
    fn score(&self, rows: &HashMap<i64, Row>, ts: &[Term], n_pass: i64) -> R<HashMap<i64, Hit>> {
        let idf: Vec<f64> = ts.iter().map(|t| (1.0 + n_pass as f64 / (1.0 + t.df as f64)).ln()).collect();
        let total = idf.iter().sum::<f64>().max(1e-9);
        let mut best: HashMap<i64, Hit> = HashMap::new();
        let mut st = self.c.prepare_cached("select cast(substr(cast(text as blob), ?, ?) as text) from m where i=?")?;
        let mut pids: Vec<&i64> = rows.keys().collect();
        pids.sort();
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
                best.insert(r.mid, Hit { s, f: 0.0, mid: r.mid, start: r.start as usize, at, kind: r.kind.clone(), date: r.date.clone(), cover });
            }
        }
        Ok(best)
    }

    /// Reciprocal-rank fusion of the lists: a message several lists rank high
    /// beats one a single list ranks first.
    fn ranked(&self, ts: &[Term], days: &[Span], span: (&str, &str), kinds: &[String], tool: bool, n_pass: i64) -> R<Vec<Hit>> {
        const WEIGHT: [(&str, f64, usize); 5] = [("bm25", 1.3, 40), ("cover", 1.0, 40), ("exact", 1.4, 30), ("day", 1.3, 12), ("new", 1.0, 10)];
        let (rows, mut lists) = self.gather(ts, days, span, kinds, tool)?;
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

    /// The next n conversation messages of the same session. Within a session
    /// ids follow the log's order; across sessions they interleave.
    fn next_conversation(&self, after: i64, n: usize) -> R<Vec<(i64, String, String)>> {
        let mut st = self.c.prepare_cached(
            "select i, kind, text from m where session=(select session from m where i=?1) and i>?1 and kind in ('user','talk','from') order by i limit ?2",
        )?;
        st.query_map(params![after, n as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
    }

    /// A hit: the message whole when it fits, else the stretch round the words.
    fn show(&self, h: &Hit, room: usize) -> R<String> {
        let t = self.text(h.mid)?;
        let head = format!("{} {} {}", h.mid, h.kind, when(&h.date));
        let mut out = if t.len() <= room + 150 {
            format!("{head} [whole]\n{}", t.trim())
        } else {
            let b0 = ceil(&t, (h.start + h.at).saturating_sub(room / 4) + room);
            let a = floor(&t, b0.saturating_sub(room));
            let b = ceil(&t, a + room);
            format!(
                "{head} [part: characters {a}-{b} of {}]\n{}{}{}",
                t.len(),
                if a > 0 { "…" } else { "" },
                t[a..b].trim(),
                if b < t.len() { "…" } else { "" }
            )
        };
        for (j, k, x) in self.next_conversation(h.mid, 1)? {
            write!(out, "\n   then {j} {k}: {}", one_line(&x, 170)).unwrap();
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn query(&self, a: &mut Vec<String>, o: &mut String) -> R<(Vec<Term>, Vec<Span>, String, String, Option<Vec<String>>, i64)> {
        let (lo, hi) = self.span(a)?;
        let only = Self::kinds(a);
        let mut notes = vec![];
        let (days, words) = self.named_days(a)?;
        let ts = self.terms(&words, &mut notes)?;
        for x in notes {
            writeln!(o, "({x})").unwrap();
        }
        let n_pass = self
            .c
            .query_row("select max(1, coalesce((select max(id) from p), 0) - (select count(*) from p where mid in (select mid from moved)))", [], |r| r.get(0))?;
        Ok((ts, days, lo, hi, only, n_pass))
    }

    pub fn recall(&self, args: Vec<String>) -> R<String> {
        let mut o = String::new();
        let mut parts: Vec<Vec<String>> = vec![vec![]];
        for x in args {
            if x == "//" {
                parts.push(vec![]);
            } else {
                parts.last_mut().unwrap().push(x);
            }
        }
        let several = parts.len() > 1;
        for (k, part) in parts.into_iter().enumerate() {
            if several {
                writeln!(o, "=== search {}: {}", k + 1, part.join(" ")).unwrap();
            }
            self.search(part, &mut o)?;
        }
        o.push_str("(a [part] or a one-line match is not the whole message. Open what you rely on before answering: open IDS)\n");
        Ok(o)
    }

    fn search(&self, mut a: Vec<String>, o: &mut String) -> R<()> {
        let n: usize = take(&mut a, "--n").and_then(|x| x.parse().ok()).unwrap_or(5);
        let order = if flag(&mut a, "--new") { "new" } else if flag(&mut a, "--old") { "old" } else { "best" };
        flag(&mut a, "--all");
        let (ts, days, lo, hi, only, n_pass) = self.query(&mut a, o)?;
        if ts.is_empty() {
            o.push_str("recall needs words: recall WORDS\n");
            return Ok(());
        }
        let conv_kinds: Vec<String> = only.clone().unwrap_or_else(|| CONVERSATION.iter().map(|s| s.to_string()).collect());
        let conv = self.ranked(&ts, &days, (&lo, &hi), &conv_kinds, false, n_pass)?;
        let all: Vec<String> = CONVERSATION.iter().map(|s| s.to_string()).collect();
        let tool = if only.is_some() { vec![] } else { self.ranked(&ts, &days, (&lo, &hi), &all, true, n_pass)? };
        if conv.is_empty() && tool.is_empty() {
            let raws: Vec<&str> = ts.iter().map(|t| t.raw.as_str()).collect();
            let range = if !lo.is_empty() || hi != "~" { format!(" between {} and {}", when(&lo), when(hi.trim_end_matches('~'))) } else { String::new() };
            writeln!(o, "nothing matches any of: {}{range}. Try other words for the same thing.", raws.join(" ")).unwrap();
            return Ok(());
        }
        let mut by_df: Vec<usize> = (0..ts.len()).collect();
        by_df.sort_by_key(|&k| if ts[k].df > 0 { ts[k].df } else { i64::MAX });
        let rare: HashSet<usize> = by_df.into_iter().take(2).collect();
        let top = conv.iter().map(|h| h.s).fold(0.0, f64::max);
        let strong: Vec<&Hit> = conv.iter().filter(|h| rare.is_subset(&h.cover) || h.s >= 0.8 * top).collect();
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
        let counts: Vec<String> = ts.iter().map(|t| format!("{}: {}", t.raw, t.df)).collect();
        writeln!(o, "{} search terms ({} passages). {} strong matches in the conversation{days_line}.", ts.len(), counts.join(", "), strong.len()).unwrap();
        if order != "best" {
            writeln!(o, "STRONG MATCHES, {} first:", if order == "new" { "newest" } else { "oldest" }).unwrap();
            let mut s = strong.clone();
            s.sort_by(|a, b| (&a.date, a.mid).cmp(&(&b.date, b.mid)));
            if order == "new" {
                s.reverse();
            }
            for h in s.iter().take(n + 3) {
                writeln!(o, "{}", self.show(h, 700)?).unwrap();
            }
            return Ok(());
        }
        let best: Vec<&Hit> = conv.iter().take(n).collect();
        if !best.is_empty() {
            o.push_str("BEST MATCHES:\n");
        }
        for h in &best {
            writeln!(o, "{}", self.show(h, 800)?).unwrap();
        }
        let best_ids: HashSet<i64> = best.iter().map(|h| h.mid).collect();
        let mut late: Vec<&Hit> = strong.iter().copied().filter(|h| !best_ids.contains(&h.mid)).collect();
        late.sort_by(|a, b| (&b.date, b.mid).cmp(&(&a.date, a.mid)));
        late.truncate(3);
        if !late.is_empty() {
            o.push_str("LATEST MATCHES (newest first; a later message overrides an earlier one):\n");
            for h in &late {
                writeln!(o, "{}", self.show(h, 500)?).unwrap();
            }
        }
        let late_ids: HashSet<i64> = late.iter().map(|h| h.mid).collect();
        let more: Vec<&Hit> = conv.iter().skip(n).take(11).filter(|h| !late_ids.contains(&h.mid)).collect();
        if !more.is_empty() {
            o.push_str("MORE MATCHES (one line each):\n");
            for h in &more {
                writeln!(o, "{} {} {} | {}", h.mid, h.kind, when(&h.date), self.stretch(h, 200)?).unwrap();
            }
        }
        let shown: HashSet<i64> = best.iter().chain(&late).chain(&more).map(|h| h.mid).collect();
        if only.is_none() {
            // The user's own short messages lose to long replies on any ranking, and are often what is asked for.
            let q = ts.iter().filter(|t| t.df > 0).map(|t| t.fts.as_str()).collect::<Vec<_>>().join(" OR ");
            let mut st = self.c.prepare_cached(
                "select p.id, p.mid, p.start, p.len, m.kind, m.date from f join p on p.id=f.rowid join m on m.i=p.mid where f match ? and m.date>=? and m.date<? and m.kind='user' order by bm25(f) limit 12",
            )?;
            let mut rows = HashMap::new();
            let mut q = st.query(params![q, &lo, &hi])?;
            while let Some(r) = q.next()? {
                rows.insert(r.get::<_, i64>(0)?, Row { mid: r.get(1)?, start: r.get(2)?, len: r.get(3)?, kind: r.get(4)?, date: r.get(5)? });
            }
            let mut own: Vec<Hit> = self.score(&rows, &ts, n_pass)?.into_values().filter(|h| !shown.contains(&h.mid)).collect();
            own.sort_by(|a, b| b.s.total_cmp(&a.s).then(b.mid.cmp(&a.mid)));
            if !own.is_empty() {
                o.push_str("THE USER'S OWN MESSAGES (one line each):\n");
                for h in own.iter().take(3) {
                    writeln!(o, "{} {} {} | {}", h.mid, h.kind, when(&h.date), self.stretch(h, 260)?).unwrap();
                }
            }
        }
        if let Some(t0) = tool.first()
            && (best.is_empty() || t0.s >= 0.75 * top)
        {
            o.push_str("FROM TOOL CALLS AND THEIR OUTPUT:\n");
            for h in tool.iter().take(if best.is_empty() { 5 } else { 2 }) {
                writeln!(o, "{}", self.show(h, 500)?).unwrap();
            }
        }
        Ok(())
    }

    pub fn timeline(&self, mut a: Vec<String>) -> R<String> {
        let mut o = String::new();
        let (ts, days, lo, hi, only, n_pass) = self.query(&mut a, &mut o)?;
        if ts.is_empty() {
            return Ok(o + "timeline needs words: timeline WORDS\n");
        }
        let kinds = only.unwrap_or_else(|| CONVERSATION.iter().map(|s| s.to_string()).collect());
        let pool = self.ranked(&ts, &days, (&lo, &hi), &kinds, false, n_pass)?;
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

    /// Messages whole, each with the message before it and the three after.
    pub fn open(&self, ids: &[i64], at: usize) -> R<String> {
        let mut o = String::new();
        if ids.is_empty() {
            return Ok("open needs message ids: open ID [ID ...]\n".into());
        }
        for &i in ids {
            let r: Option<(String, String, String)> = self
                .c
                .query_row("select kind, date, text from m where i=?", [i], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
            let Some((k, d, t)) = r else {
                writeln!(o, "{i}: no such message").unwrap();
                continue;
            };
            let prev: Option<(i64, String, String)> = self
                .c
                .query_row(
                    "select i, kind, text from m where session=(select session from m where i=?1) and i<?1 and kind in ('user','talk','from') order by i desc limit 1",
                    [i],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok();
            if let Some((j, k2, x)) = prev {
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
        let mut st = self.c.prepare(
            "select * from (select i, kind, date, text from m where session=(select session from m where i=?1) and i<?1 order by i desc limit ?2)
             union all select * from (select i, kind, date, text from m where session=(select session from m where i=?1) and i>=?1 order by i limit ?2+1)
             order by 1",
        )?;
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
        let mut st = self.c.prepare("select i, kind, date, text from m where date>=? and date<? order by date, i")?;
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
    /// tool traffic apart. Scans newest first and stops once both lists are full.
    pub fn grep(&self, mut a: Vec<String>) -> R<String> {
        let (lo, hi) = self.span(&mut a)?;
        let only = Self::kinds(&mut a);
        let n: usize = take(&mut a, "--n").and_then(|x| x.parse().ok()).unwrap_or(12);
        let pat = a.join(" ");
        let r = match Regex::new(&format!("(?i){pat}")) {
            Ok(r) => r,
            Err(e) => return Ok(format!("not a regular expression ({e}); use recall for words\n")),
        };
        let (sql, args) = if let Some(ref kinds) = only {
            let sql = format!("select i, kind, date, text from m where date>=? and date<? and kind in ({}) order by date desc, i desc", in_list(kinds.len()));
            let mut args: Vec<Sql> = vec![Sql::Text(lo), Sql::Text(hi)];
            args.extend(kinds.iter().cloned().map(Sql::Text));
            (sql, args)
        } else {
            ("select i, kind, date, text from m where date>=? and date<? order by date desc, i desc".to_owned(), vec![Sql::Text(lo), Sql::Text(hi)])
        };
        let mut st = self.c.prepare(&sql)?;
        let mut q = st.query(params_from_iter(args))?;
        let (mut conv, mut tool) = (vec![], vec![]);
        let mut scanned = true;
        while let Some(row) = q.next()? {
            if conv.len() >= n && (only.is_some() || tool.len() >= n) {
                scanned = false;
                break;
            }
            let k: String = row.get(1)?;
            let is_conv = only.is_some() || CONVERSATION.contains(&k.as_str());
            if (is_conv && conv.len() >= n) || (!is_conv && tool.len() >= n) {
                continue;
            }
            let t: String = row.get(3)?;
            if let Some(m) = r.find(&t) {
                let s = floor(&t, m.start().saturating_sub(150));
                let e = ceil(&t, m.end() + 250);
                let line = format!("{} {k} {} | {}{}", row.get::<_, i64>(0)?, when(&row.get::<_, String>(2)?), if s > 0 { "…" } else { "" }, one_line(&t[s..e], 400));
                if is_conv { conv.push(line) } else { tool.push(line) }
                if conv.len() >= n && (only.is_some() || tool.len() >= n) {
                    if q.next()?.is_some() {
                        scanned = false;
                    }
                    break;
                }
            }
        }
        let mut o = String::new();
        for (name, hs) in [("conversation", &conv), ("tool calls and output", &tool)] {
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
}
