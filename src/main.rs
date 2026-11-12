//! hippo2: a memory daemon. It reads harness session logs itself, keeps every
//! message verbatim in one SQLite file per memory, and serves read-only
//! recall tools over MCP. No model is ever called.

mod claude;
mod ingest;
mod libri;
mod mcp;
mod search;
mod spell;
mod store;
mod time;

use std::time::{Duration, Instant};

const USAGE: &str = "\
hippo2 serve [--interval SECONDS]   watch the harness logs and file new messages (default every 1 s)
hippo2 ingest                       one ingest pass, then exit
hippo2 mcp                          MCP server on stdio
hippo2 memories                     list memories
hippo2 [--memory NAME] recall WORDS | open ID... | around ID [K] | timeline WORDS | day DATE | grep REGEX
                                    the MCP tools from the command line (memory defaults to main)
environment: HIPPO2_HOME (default ~/.local/share/hippo2), HIPPO2_CLAUDE_PROJECTS (default ~/.claude/projects),
             HIPPO2_LIBRI_CONFIG (default /etc/libri/libri.toml; HIPPO2_OFF=libri skips Libri),
             HIPPO2_OFF=spell (no spelling repair)";

fn main() {
    let mut a: Vec<String> = std::env::args().skip(1).collect();
    let mut memory = ingest::DEFAULT_MEMORY.to_owned();
    if let Some(k) = a.iter().position(|x| x == "--memory") {
        a.remove(k);
        if k < a.len() {
            memory = a.remove(k);
        }
    }
    let cmd = if a.is_empty() { String::new() } else { a.remove(0) };
    let result: Result<(), String> = match cmd.as_str() {
        "serve" => serve(a.iter().position(|x| x == "--interval").and_then(|k| a.get(k + 1)?.parse().ok()).unwrap_or(1.0)),
        "ingest" => run_pass(),
        "mcp" => mcp::serve().map_err(|e| e.to_string()),
        "memories" => {
            store::memories().iter().for_each(|m| println!("{m}"));
            Ok(())
        }
        "recall" | "open" | "around" | "timeline" | "day" | "grep" => {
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
        let p = ing.pass(src.as_ref()).map_err(|e| e.to_string())?;
        println!("{name}: {} files, {} MB, {} messages in {:.2} s", p.files, p.bytes / 1_000_000, p.messages, t.elapsed().as_secs_f64());
    }
    Ok(())
}

fn serve(interval: f64) -> Result<(), String> {
    let mut ing = ingest::Ingest::open().map_err(|e| e.to_string())?;
    let sources = sources();
    // Polling a directory listing and file sizes each second costs under a
    // millisecond for ~1,000 logs; inotify would add a dependency for no gain yet.
    loop {
        for (name, src) in &sources {
            let t = Instant::now();
            match ing.pass(src.as_ref()) {
                Ok(p) if p.messages > 0 => eprintln!("{name}: filed {} messages from {} files in {} ms", p.messages, p.files, t.elapsed().as_millis()),
                Ok(_) => {}
                Err(e) => eprintln!("{name}: ingest failed: {e}"),
            }
        }
        std::thread::sleep(Duration::from_secs_f64(interval));
    }
}

/// The logs this host has: Claude Code's always, Libri's stores when Libri is here.
fn sources() -> Vec<(&'static str, Box<dyn ingest::Format>)> {
    let mut out: Vec<(&'static str, Box<dyn ingest::Format>)> =
        vec![("claude-code", Box::new(claude::ClaudeCode { root: claude::ClaudeCode::default_root() }))];
    let off = std::env::var("HIPPO2_OFF").unwrap_or_default();
    if !off.split(',').any(|x| x == "libri")
        && let Some(l) = libri::Libri::discover()
    {
        out.push(("libri", Box::new(l)));
    }
    out
}
