//! Spelling repair, ported from the Fable prototype (a7297f8). The chat's own
//! vocabulary is the dictionary. A search word the chat never uses is
//! replaced by its nearest frequent spelling there (one edit; two in a word
//! of seven letters or more that starts the same; adjacent swaps count once;
//! ties go to the like-sounding and then the commoner word). A name typed as
//! two words is also searched as one. A word the chat uses one to three times
//! gets a hint only, since the rare spelling may be the message asked about.
//! Measured: first search finds the source 60% vs 49% on 159 one-typo queries.

use crate::search::{Term, stem};
use crate::store::grams;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;

type R<T> = rusqlite::Result<T>;

/// Edits between two spellings; two neighbouring letters swapped count once.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev2: Vec<usize> = vec![];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        for j in 1..=b.len() {
            let mut d = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + (a[i - 1] != b[j - 1]) as usize);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(prev2[j - 2] + 1);
            }
            cur.push(d);
        }
        prev2 = std::mem::replace(&mut prev, cur);
    }
    prev[b.len()]
}

/// A rough key for how a word sounds: like consonants together, doubled
/// letters once, inner vowels dropped.
fn sound(w: &str) -> String {
    let w: String = w.replace("ph", "f").replace("ck", "k").chars().map(|c| match c {
        'c' | 'q' => 'k',
        'z' => 's',
        'y' => 'i',
        x => x,
    }).collect();
    let mut d: Vec<char> = w.chars().collect();
    d.dedup();
    let mut out = String::from(d[0]);
    out.extend(d[1..].iter().filter(|c| !"aeiouh".contains(**c)));
    out
}

fn passages_matching(c: &Connection, word: &str, has_conv: bool, has_moved: bool) -> R<i64> {
    let q = format!("\"{word}\"");
    match (has_conv, has_moved) {
        (true, false) => c.query_row("select count(*) from f_conv where f_conv match ?", [&q], |r| r.get(0)),
        (true, true) => c.query_row(
            "select count(*) from f_conv join p_conv on p_conv.id=f_conv.rowid where f_conv match ? and p_conv.mid not in (select mid from moved)",
            [&q],
            |r| r.get(0),
        ),
        (false, false) => c.query_row("select count(*) from f where f match ?", [&q], |r| r.get(0)),
        (false, true) => c.query_row(
            "select count(*) from f join p on p.id=f.rowid where f match ? and p.mid not in (select mid from moved)",
            [&q],
            |r| r.get(0),
        ),
    }
}

/// The chat's words closest in spelling to w that it uses far more than w.
fn near(c: &Connection, w: &str, df: i64, limit: Option<usize>, has_conv: bool, has_moved: bool) -> R<Vec<(String, i64)>> {
    let gs: Vec<String> = grams(w).into_iter().collect();
    let len = w.chars().count();
    let limit = limit.unwrap_or(if len <= 5 { 1 } else { 2 });
    let sql = format!(
        "select g.word, v.df from g join v on v.word=g.word where g.gram in ({}) and v.df>=? group by g.word order by count(*) desc, v.df desc limit 150",
        vec!["?"; gs.len()].join(",")
    );
    let mut args: Vec<rusqlite::types::Value> = gs.into_iter().map(Into::into).collect();
    args.push((3.max(10 * df)).into());
    let mut st = c.prepare_cached(&sql)?;
    let mut out: Vec<(usize, bool, i64, String)> = vec![];
    let mut q = st.query(rusqlite::params_from_iter(args))?;
    while let Some(r) = q.next()? {
        let (cand, n): (String, i64) = (r.get(0)?, r.get(1)?);
        if cand.chars().count().abs_diff(len) > limit || stem(&cand) == stem(w) {
            continue;
        }
        let d = distance(w, &cand);
        // two edits only in a long word that starts the same
        if d == 1 || (d <= limit && cand.chars().next() == w.chars().next() && len >= 7) {
            out.push((d, sound(&cand) != sound(w), -n, cand));
        }
    }
    out.sort();
    let mut got: Vec<(usize, bool, String, i64)> = vec![];
    for (d, s, _, cand) in out.into_iter().take(6) {
        let n = passages_matching(c, &cand, has_conv, has_moved)?;
        let min_n = if d == 1 { 3.max(10 * df) } else { 3.max(20 * df) };
        // a second spelling only when it is as close as the first and not far rarer
        if n >= min_n && (got.is_empty() || ((d, s) == (got[0].0, got[0].1) && n * 20 >= got[0].3)) {
            got.push((d, s, cand, n));
        }
    }
    Ok(got.into_iter().take(2).map(|(_, _, cand, n)| (cand, n)).collect())
}

fn common_word(c: &Connection, w: &str) -> R<bool> {
    Ok(c.query_row("select 1 from v where word=? and df>=3", [w], |_| Ok(())).optional()?.is_some())
}

fn respell(c: &Connection, t: &mut Term, notes: &mut Vec<String>, has_conv: bool, has_moved: bool) -> R<()> {
    let w = t.toks[0].clone();
    let wlen = w.chars().count();
    let max_rare = if wlen >= 7 { 15 } else { 3 };
    if t.toks.len() > 1 || wlen < 4 || !w.chars().all(char::is_alphabetic) || t.df > max_rare {
        return Ok(());
    }
    let was = t.df;
    let mut found = near(c, &w, was, None, has_conv, has_moved)?;
    if found.is_empty() && was == 0 {
        // two words run together
        let chars: Vec<char> = w.chars().collect();
        for k in 3..chars.len().saturating_sub(2) {
            let (a, b): (String, String) = (chars[..k].iter().collect(), chars[k..].iter().collect());
            if common_word(c, &a)? && common_word(c, &b)? {
                found = vec![(format!("{a} {b}"), 0)];
                break;
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let names = found.iter().map(|(x, n)| if *n > 0 { format!("'{x}' ({n} passages)") } else { format!("'{x}'") }).collect::<Vec<_>>().join(" or ");
    if was > 0 {
        // Auto-expand recurring typos: long words (>=7 chars) at >=25x ratio,
        // short words (<=6 chars) only at >=50x ratio so rare real words like 'beard' stay clean.
        let ratio = if wlen >= 7 { 25 } else { 50 };
        if found[0].1 >= ratio * was && distance(&w, &found[0].0) == 1 {
            for (x, _) in &found {
                t.also(c, x, has_conv, has_moved)?;
            }
            notes.push(format!("'{w}' is rare ({was} passages); also searched {names}"));
        } else {
            notes.push(format!("'{w}' is rare in the chat ({was} passages); it far more often has {names}: search that if it is the thing meant"));
        }
        return Ok(());
    }
    for (x, _) in &found {
        t.also(c, x, has_conv, has_moved)?;
    }
    notes.push(format!("'{w}' occurs nowhere in the chat; searched its nearest spelling there instead: {names}. Check the matches are the thing meant, and use the chat's spelling"));
    Ok(())
}

pub fn repair(c: &Connection, ts: &mut [Term], seen: &mut HashSet<String>, notes: &mut Vec<String>, has_conv: bool, has_moved: bool) -> R<()> {
    let mut joined: HashSet<usize> = HashSet::new();
    for k in 0..ts.len().saturating_sub(1) {
        // one name typed as two words: "job maxxer", "uni chat"
        let (a, b) = (&ts[k], &ts[k + 1]);
        let j = format!("{}{}", a.toks.last().unwrap(), b.toks[0]);
        if a.toks.len() > 1 || b.toks.len() > 1 || !j.chars().all(char::is_alphabetic) || seen.contains(&j) {
            continue;
        }
        let one = if common_word(c, &j)? {
            vec![(j.clone(), 0)]
        } else if a.df.min(b.df) <= 50 && j.chars().count() >= 6 {
            near(c, &j, 0, Some(1), has_conv, has_moved)?
        } else {
            vec![]
        };
        if let Some((x, _)) = one.into_iter().next() {
            seen.insert(x.clone());
            let rare = if ts[k].df <= ts[k + 1].df { k } else { k + 1 };
            ts[rare].also(c, &x, has_conv, has_moved)?;
            joined.insert(rare);
            notes.push(format!("also searched '{x}', which the chat writes as one word"));
        }
    }
    for (k, t) in ts.iter_mut().enumerate() {
        if !joined.contains(&k) {
            respell(c, t, notes, has_conv, has_moved)?;
        }
    }
    Ok(())
}
