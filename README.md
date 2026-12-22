# hippo2

**A fast, verbatim, model-free memory daemon in Rust.** `hippo2` reads every
coding agent's session logs into one SQLite file per memory (FTS5, Porter
stemmer, BM25 ranking, and vocabulary-based spelling repair) and serves
read-only recall tools over [MCP](https://modelcontextprotocol.io). No LLM is
ever called on write or read.

- **One binary** backed by plain SQLite files you own forever.
- **Verbatim storage:** every user turn, assistant reply, tool call, and output
  is indexed without summarization or drift.
- **Multi-harness:** ingests [Libri Core](https://github.com/getlibri/libri),
  Claude Code, Codex, OpenCode, omp, and Muse Code.
- **Cross-platform:** runs on Linux (`x86_64`, `aarch64`) and macOS (Apple
  Silicon, `aarch64-darwin`) via Nix or Cargo.

## Commands

```sh
hippo2 serve                           # ingest new log lines every second
hippo2 ingest                          # run one ingest pass, then exit
hippo2 reindex                         # ensure conversation FTS5 indexes are up to date
hippo2 mcp                             # stdio MCP server: recall, recent, open, around, timeline, day, grep, memory_use, memory_move
hippo2 [--memory NAME] recall WORDS    # run any recall tool from the CLI (recall, recent, grep, ...)
```

## Supported Harnesses

Each reader keeps what the user typed, the assistant's replies, and tool calls
with their output, while dropping thinking blocks, injected system context,
compaction summaries, and subagent logs.

| Reader | Source | Notes |
|---|---|---|
| `libri-core` | `GET /v1/events?deltas=false` on `client.sock` | Whole items past a cursor in `state.db`; skips ephemeral sessions; enabled when `$HIPPO2_HOME/libri-core.token` holds a `read` credential (`libri credential add hippo2 --scope read`). |
| `claude-code` | `~/.claude/projects/*/*.jsonl` | Append-only incremental tailing. |
| `codex` | `~/.codex/sessions/Y/M/D/rollout-*.jsonl`, `~/.codex/archived_sessions/` | Skips sessions with originator `libri` to avoid double-recording. |
| `omp` | `~/.omp/agent/sessions/*/*.jsonl` | |
| `muse` | `~/.local/share/muse/sessions/Y/M/D/<id>/session.jsonl` | Run events only. |
| `opencode` | `~/.local/share/opencode/opencode.db`, `opencode-stable.db` | Read-only SQLite incremental cursor. |

Sessions driven by `libri-core` are recorded once from the core's log; their
underlying harness session IDs (`handle`) are automatically deduplicated from
harness log files. Set `HIPPO2_OFF=codex,muse` to disable specific readers.

## Named Memories & Routing

Every session files to `main` until one of three routing mechanisms assigns it:

1. **Tool call:** calling `memory_use(name)` switches the session's filing and
   reads to `name` from that turn onward.
2. **Libri Core label:** a session started with `labels.memory = "<name>"`
   files directly into `<name>` from turn 1.
3. **Directory rules:** set `HIPPO2_DIRECTORY_MEMORIES=/path/to/work=work,/tmp=scratch`
   (or `directoryMemories` in the NixOS module) so sessions started under a
   folder file into that memory automatically.

Use `memory_move(from_id, to_id, memory)` to refile a range of messages from
one memory to another. `msg` rows are append-only; moved rows are copied into
the destination and hidden from the source via the `moved` table and view `m`.

## Storage Layout & Time Zones

- `$HIPPO2_HOME/memories/<name>.db`: one WAL-mode SQLite file per memory.
- `$HIPPO2_HOME/state.db`: file offsets, core cursors, and append-only routing
  and move tables.

`hippo2 mcp` keeps persistent read-only WAL connections per memory so SQLite's
page cache and prepared statements stay hot across calls, while SQLite WAL
allows concurrent readers beside the single `hippo2 serve` writer with no
custom socket protocol. Conversation messages (`user`, `talk`, `from`) also
maintain a compact `p_conv`/`f_conv` FTS5 index for sub-50ms recall.

Timestamps are stored in UTC and displayed/grouped in the local time zone
(`HIPPO2_TZ` or the system time zone).

## Install & Run

### With Nix (Linux x86_64/ARM64 & macOS Apple Silicon)

```sh
nix run github:getlibri/hippo2 -- serve
nix run github:getlibri/hippo2 -- recall "deployment"
```

### Build from Source with Cargo (no Nix required)

```sh
git clone https://github.com/getlibri/hippo2
cd hippo2
cargo build --release
./target/release/hippo2 serve
```

### NixOS Module

```nix
{
  inputs.hippo2.url = "github:getlibri/hippo2";

  outputs = { nixpkgs, hippo2, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      modules = [
        hippo2.nixosModules.default
        {
          services.hippo2 = {
            enable = true;
            user = "alice";        # account whose harness logs are read
            readers = [ "alice" ]; # accounts permitted to run `hippo2 mcp`
            directoryMemories = {
              "/home/alice/work" = "work";
            };
          };
        }
      ];
    };
  };
}
```

The NixOS service runs `hippo2 serve` as `user` with memories in
`/var/lib/hippo2` (`0750` owner `user`, group `hippo2`, files `0640`), keeping
the user's home directory mounted read-only. Multiple isolated instances are
supported via `services.hippo2.instances.<name>`.

## License

Apache License 2.0.
