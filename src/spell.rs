//! Spelling repair: not yet built (layer 3).

use crate::search::Term;
use rusqlite::Connection;
use std::collections::HashSet;

pub fn repair(_c: &Connection, _ts: &mut [Term], _seen: &mut HashSet<String>, _notes: &mut Vec<String>) -> rusqlite::Result<()> {
    Ok(())
}
