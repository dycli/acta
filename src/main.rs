//! hippo2: a memory daemon. It reads harness session logs itself, keeps every
//! message verbatim in one SQLite file per memory, and serves read-only
//! recall tools over MCP. No model is ever called.

mod agy;
mod backfill;
mod claude;
mod codex;
mod dsh;
mod grok;
mod ingest;
mod libri;
mod libri_core;
mod mcp;
mod muse;
mod omp;
mod opencode;
mod pi;
mod search;
mod spell;
mod store;
mod time;
mod vibe;

use std::time::{Duration, Instant};

const USAGE: &str = "\
hippo2 serve [--interval SECONDS]   watch the harness logs and file new messages (default every 1 s)
hippo2 ingest                       one ingest pass, then exit
hippo2 backfill DIR                 import the harness history only the old hippo store DIR still holds (once)
hippo2 mcp                          MCP server on stdio
hippo2 memories                     list memories
hippo2 reindex                      ensure conversation FTS5 indexes exist on all memories
hippo2 [--memory NAME] recall WORDS | recent [HOURS] | open ID... | around ID [K] | timeline WORDS | day DATE | grep REGEX
                                    the MCP tools from the command line (memory defaults to main)
environment: HIPPO2_HOME (default ~/.local/share/hippo2); HIPPO2_TZ (days and times shown; default the system zone);
             log locations HIPPO2_CLAUDE_PROJECTS (~/.claude/projects), HIPPO2_CODEX_HOME (~/.codex),
             HIPPO2_OMP_SESSIONS (~/.omp/agent/sessions), HIPPO2_PI_SESSIONS (~/.pi/agent/sessions),
             HIPPO2_OPENCODE_DATA (~/.local/share/opencode), HIPPO2_MUSE_SESSIONS (~/.local/share/muse/sessions),
             HIPPO2_AGY_BRAIN (~/.gemini/antigravity-cli/brain), HIPPO2_DSH_SESSIONS (~/.dsh/sessions),
             HIPPO2_GROK_SESSIONS (~/.grok/sessions), HIPPO2_VIBE_SESSIONS (~/.vibe/logs/session/unified),
             HIPPO2_LIBRI_CONFIG (/etc/libri/libri.toml);
             the Libri core: HIPPO2_LIBRI_CORE_SOCKET (libri-core/client.sock in $XDG_RUNTIME_DIR, else /run/user/UID), and
             HIPPO2_LIBRI_CORE_TOKEN_FILE ($HIPPO2_HOME/libri-core.token), a read credential, without which it is not read;
             HIPPO2_DIRECTORY_MEMORIES=FOLDER=MEMORY,... files sessions run in a folder (or below it) to that memory;
             HIPPO2_MEMORY=NAME starts `hippo2 mcp` in that memory (set by a host such as Libri);
             HIPPO2_OFF=NAME,... turns off readers (libri-core, claude-code, codex, omp, pi, opencode, muse, agy, dsh, grok, vibe, libri) or spelling repair (spell)";

fn parse_memory(a: &mut Vec<String>) -> Result<String, String> {
    let Some(k) = a.iter().position(|x| x == "--memory") else {
        return Ok(ingest::DEFAULT_MEMORY.to_owned());
    };
    a.remove(k);
    if k >= a.len() {
        return Err("--memory requires a memory name".into());
    }
    let memory = a.remove(k);
    if !store::valid_name(&memory) {
        return Err(format!("'{memory}' is not a memory name: lower-case letters, digits and dashes"));
    }
    Ok(memory)
}

fn parse_interval(a: &[String]) -> Result<Duration, String> {
    let Some(k) = a.iter().position(|x| x == "--interval") else {
        return Ok(Duration::from_secs(1));
    };
    let raw = a.get(k + 1).ok_or_else(|| "--interval requires a positive number of seconds".to_owned())?;
    let secs: f64 = raw.parse().map_err(|_| format!("invalid --interval '{raw}': must be a finite positive number"))?;
    if !secs.is_finite() || secs <= 0.0 {
        return Err(format!("invalid --interval '{raw}': must be a finite positive number"));
    }
    Duration::try_from_secs_f64(secs).map_err(|_| format!("invalid --interval '{raw}': out of range"))
}

fn main() {
    let mut a: Vec<String> = std::env::args().skip(1).collect();
    let mut memory = match parse_memory(&mut a) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("hippo2: {e}");
            std::process::exit(1);
        }
    };
    let cmd = if a.is_empty() { String::new() } else { a.remove(0) };
    let result: Result<(), String> = match cmd.as_str() {
        "serve" => parse_interval(&a).and_then(serve),
        "ingest" => run_pass(),
        "backfill" => match a.first() {
            Some(dir) => backfill(std::path::Path::new(dir)),
            None => Err("backfill needs the old hippo store's folder, as in /etc/libri/libri.toml [hippo] dir".into()),
        },
        "mcp" => mcp::serve().map_err(|e| e.to_string()),
        "memories" => {
            store::memories().iter().for_each(|m| println!("{m}"));
            Ok(())
        }
        "reindex" => reindex_all(),
        "recall" | "recent" | "open" | "around" | "timeline" | "day" | "grep" => {
            let args = tool_args(&cmd, &a);
            let t = Instant::now();
            let r = mcp::call(&mut memory, &cmd, &args);
            eprintln!("({} ms)", t.elapsed().as_millis());
            r.map(|t| print!("{t}"))
        }
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("hippo2: {e}");
        std::process::exit(1);
    }
}

fn tool_args(cmd: &str, a: &[String]) -> serde_json::Value {
    use serde_json::json;
    // Re-quote words holding spaces so the query parser sees the shell's grouping.
    let joined = a.iter().map(|x| if x.contains(' ') { format!("'{x}'") } else { x.clone() }).collect::<Vec<_>>().join(" ");
    let n = |k: usize| a.get(k).and_then(|x| x.parse::<i64>().ok());
    match cmd {
        "recent" => json!({"hours": n(0).unwrap_or(72), "limit": n(1).unwrap_or(15)}),
        "open" => json!({"ids": a.iter().filter_map(|x| x.parse::<i64>().ok()).collect::<Vec<_>>()}),
        "around" => json!({"id": n(0), "k": n(1).unwrap_or(5)}),
        "day" => json!({"date": a.first(), "page": n(1).unwrap_or(1), "all": a.iter().any(|x| x == "--all")}),
        "grep" => json!({"pattern": a.join(" ")}),
        _ => json!({"query": joined}),
    }
}

fn run_pass() -> Result<(), String> {
    let mut ing = ingest::Ingest::open().map_err(|e| e.to_string())?;
    for (name, src) in sources() {
        let t = Instant::now();
        let p = ing.pass(&src).map_err(|e| e.to_string())?;
        println!("{name}: {} files, {} MB, {} messages in {:.2} s", p.files, p.bytes / 1_000_000, p.messages, t.elapsed().as_secs_f64());
    }
    Ok(())
}

fn backfill(dir: &std::path::Path) -> Result<(), String> {
    // The live logs first: a session they hold is not imported.
    run_pass()?;
    let mut ing = ingest::Ingest::open().map_err(|e| e.to_string())?;
    let t = Instant::now();
    let r = backfill::run(&mut ing, dir)?;
    println!(
        "backfill: {} harness records read, {} added, {} sessions already held from live logs, {} already stored, {} off the record, in {:.2} s",
        r.read,
        r.added,
        r.live_sessions,
        r.duplicates,
        r.off_record,
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

fn reindex_all() -> Result<(), String> {
    for name in store::memories() {
        let t = Instant::now();
        store::Writer::open(&name).map_err(|e| format!("{name}: {e}"))?;
        println!("{name}: ready in {} ms", t.elapsed().as_millis());
    }
    Ok(())
}

fn serve(interval: Duration) -> Result<(), String> {
    // Ensure all existing memories have the fast conversation index on startup.
    for name in store::memories() {
        if let Err(e) = store::Writer::open(&name) {
            eprintln!("{name}: index migration failed: {e}");
        }
    }
    let mut ing = ingest::Ingest::open().map_err(|e| e.to_string())?;
    let sources = sources();
    // Polling directory listings and file sizes each second costs a few
    // milliseconds for ~5,000 logs; inotify would add a dependency for no gain yet.
    loop {
        for (name, src) in &sources {
            let t = Instant::now();
            match ing.pass(src) {
                Ok(p) if p.messages > 0 => eprintln!("{name}: filed {} messages from {} files in {} ms", p.messages, p.files, t.elapsed().as_millis()),
                Ok(_) => {}
                Err(e) => eprintln!("{name}: ingest failed: {e}"),
            }
        }
        std::thread::sleep(interval);
    }
}

/// The logs this host has. A reader whose logs are absent costs one failed
/// directory listing a pass; Libri's is added only where Libri is configured.
fn sources() -> Vec<(&'static str, ingest::Source)> {
    use ingest::Source::{Lines, Table};
    let off = std::env::var("HIPPO2_OFF").unwrap_or_default();
    let on = |name: &str| !off.split(',').any(|x| x == name);
    let mut out: Vec<(&'static str, ingest::Source)> = Vec::new();
    // First: the core's log names the harness sessions it runs, which the
    // file readers then leave out.
    if let Some(c) = libri_core::Core::discover() {
        out.push((libri_core::HARNESS, ingest::Source::Core(c)));
    }
    out.extend([
        ("claude-code", Lines(Box::new(claude::ClaudeCode { root: claude::ClaudeCode::default_root() }))),
        ("codex", Lines(Box::new(codex::Codex { root: codex::Codex::default_root() }))),
        ("omp", Lines(Box::new(omp::Omp { root: omp::Omp::default_root() }))),
        ("pi", Lines(Box::new(pi::Pi { root: pi::Pi::default_root() }))),
        ("muse", Lines(Box::new(muse::Muse { root: muse::Muse::default_root() }))),
        ("agy", Lines(Box::new(agy::Agy { root: agy::Agy::default_root() }))),
        ("opencode", Table(Box::new(opencode::OpenCode { root: opencode::OpenCode::default_root() }))),
        ("grok", Table(Box::new(grok::Grok { root: grok::Grok::default_root() }))),
        ("dsh", Table(Box::new(dsh::Dsh { root: dsh::Dsh::default_root() }))),
        ("vibe", Table(Box::new(vibe::Vibe { root: vibe::Vibe::default_root() }))),
    ]);
    if let Some(l) = libri::Libri::discover() {
        out.push(("libri", Lines(Box::new(l))));
    }
    out.retain(|(name, _)| on(name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cli_memory_flag() {
        let mut args: Vec<String> = vec!["recall".into(), "hello".into()];
        assert_eq!(parse_memory(&mut args).unwrap(), "main");
        assert_eq!(args, ["recall", "hello"]);

        let mut args: Vec<String> = vec!["--memory".into(), "jobs-2".into(), "recall".into()];
        assert_eq!(parse_memory(&mut args).unwrap(), "jobs-2");
        assert_eq!(args, ["recall"]);

        for bad in ["../etc", "BadName", "a_b", "", "a b"] {
            let mut args: Vec<String> = vec!["--memory".into(), bad.into(), "recall".into()];
            assert!(parse_memory(&mut args).is_err(), "{bad} should fail");
        }
        let mut missing: Vec<String> = vec!["--memory".into()];
        assert!(parse_memory(&mut missing).is_err());
    }

    #[test]
    fn validates_serve_interval_flag() {
        assert_eq!(parse_interval(&[]).unwrap(), Duration::from_secs(1));
        assert_eq!(parse_interval(&["--interval".into(), "0.5".into()]).unwrap(), Duration::from_millis(500));
        for bad in ["0", "-1", "NaN", "inf", "-inf", "1e309", "abc"] {
            assert!(parse_interval(&["--interval".into(), bad.into()]).is_err(), "{bad} should fail");
        }
        assert!(parse_interval(&["--interval".into()]).is_err());
    }
}
