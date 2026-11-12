# hippo2

A memory daemon. It reads harness session logs itself, keeps every message
word for word in one SQLite file per memory (FTS5, porter, BM25), and serves
read-only recall tools over MCP. No model is ever called. Design:
`~/ark/hippo-climb/SPEC.md`; search and spelling repair are ported from the
Fable prototype (hippo-climb a7297f8).

    hippo2 serve                 file new log lines every second
    hippo2 mcp                   stdio MCP server: recall, open, around, timeline, day, grep, memory_use
    hippo2 [--memory NAME] recall WORDS     the tools from the command line

Claude Code:

    {"mcpServers": {"hippo2": {"command": "hippo2", "args": ["mcp"]}}}

## Layout

- `~/.local/share/hippo2/memories/NAME.db`: one memory. Table `m` is
  append-only; each row's `uid` is `host:harness:session:record`, so stores
  from several machines can merge with INSERT OR IGNORE.
- `~/.local/share/hippo2/state.db`: log offsets, and `assignments`, one
  append-only event per memory_use call.

## Memories

A session files to `main` until the model calls `memory_use(name)`; the
daemon sees that call in the session log and files the session's turns from
there on to `name`. The MCP server switches its reads at the same call, and a
resumed Claude Code session reads its last memory again
(CLAUDE_CODE_SESSION_ID).

## Reads

The MCP server opens the memory file read-only for each call. WAL lets
readers run beside the daemon's single writer, so there is no socket protocol.

## Harnesses

`src/ingest.rs` defines `Format` (list log files, parse one line of a file).
Readers: Claude Code (`src/claude.rs`) and Libri (`src/libri.rs`).

The Libri reader takes Libri's own chat and worker sessions from the stores of
Libri's memory service (paths from /etc/libri/libri.toml), skips the records
that service imported from harness logs, and files a named Libri memory's store
to the hippo2 memory of the same id. It is isolated so it can be deleted with
one module and one line in `sources()`; `HIPPO2_OFF=libri` turns it off.

## Evaluation

`evaluation/`: converts the hippo-climb store and compares hippo2's first
search with the prototype's on the question banks, no model.
