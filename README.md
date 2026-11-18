# hippo2

A memory daemon. It reads every harness's session logs itself, keeps every
message word for word in one SQLite file per memory (FTS5, porter, BM25),
and serves read-only recall tools over MCP. No model is ever called. Design:
`~/ark/hippo-climb/SPEC.md`; search and spelling repair are ported from the
Fable prototype (hippo-climb a7297f8).

    hippo2 serve                 file new log lines every second
    hippo2 ingest                one pass, then exit
    hippo2 backfill DIR          import history only the old hippo store DIR still holds (once)
    hippo2 mcp                   stdio MCP server: recall, open, around, timeline, day, grep, memory_use, memory_move
    hippo2 [--memory NAME] recall WORDS     the tools from the command line

## Harnesses

Each reader keeps what the user typed, the assistant's replies, tool calls
and their output, and drops thinking, injected context (instructions,
reminders, environment blocks), compaction summaries and subagent sessions.

| Reader | Logs | Notes |
|---|---|---|
| `libri-core` (`src/libri_core.rs`) | The Libri core's log, `GET /v1/events?deltas=false` on its `client.sock` | Whole messages and tool calls past a cursor kept in `state.db`; ephemeral sessions left out; on only where `$HIPPO2_HOME/libri-core.token` holds a credential with the `read` scope (`libri credential add hippo2 --scope read`) |
| `claude-code` (`src/claude.rs`) | `~/.claude/projects/*/*.jsonl` | Claude Code deletes logs after 30 days; see Backfill |
| `codex` (`src/codex.rs`) | `~/.codex/sessions/Y/M/D/rollout-*.jsonl`, `~/.codex/archived_sessions/` | user text from `user_message` events; sessions with originator `libri` left out |
| `omp` (`src/omp.rs`) | `~/.omp/agent/sessions/*/*.jsonl` | |
| `muse` (`src/muse.rs`) | `~/.local/share/muse/sessions/Y/M/D/<id>/session.jsonl` | run events only |
| `opencode` (`src/opencode.rs`) | `~/.local/share/opencode/opencode.db`, `opencode-stable.db` | SQLite, read-only, past an update-time cursor |
| `libri` (`src/libri.rs`) | Libri's chat stores and worker logs (`task/<id>/log.jsonl`, dated lines), from `/etc/libri/libri.toml` | Libri's own records only; delete with one module and one line in `sources()` |

Libri's own turns are recorded once, from Libri's record. Libri keeps one
harness session per chat and worker and lists them in
`<state>/sessions/<chat>.json`; their messages are dropped from the Claude
Code and OpenCode logs as they are filed. Codex sessions with originator
`libri` are left out whole. Libri keeps its omp, Pi and Muse sessions in its
own state folder, which no reader looks at. A session the Libri core runs is
recorded once, from the core's log: each session's record names the
harness's own id for it (its `handle`), and the harness's log of that id is
left out. `HIPPO2_OFF=codex,...` turns readers off.

A log file is read from the byte offset reached last time. One that shrank
or whose first bytes changed was rewritten and is read again from the start;
the uid check (`host:harness:session:record`) drops what is already stored.

## Memories

A session files to `main` until the model calls `memory_use(name)`; the
daemon sees that call in the session log and files the session's turns from
there on to `name`. The MCP server switches its reads at the same call, and
a resumed Claude Code session reads its last memory again
(CLAUDE_CODE_SESSION_ID). A host that runs a harness for a named memory sets
`HIPPO2_MEMORY=<name>` on `hippo2 mcp`, which then starts there (Libri does,
for a named memory's chat and workers; their turns file by Libri's record).

A host can route folders: sessions run in a listed folder, or any folder
below it, file to that folder's memory from their first message
(`HIPPO2_DIRECTORY_MEMORIES=/home/bridge/ark/hippo-climb=trial,/tmp=trial`,
or the module's `directoryMemories`). Every reader takes the folder from its
log: Claude Code's `cwd`, Codex's session `cwd`, Muse's `workspace_root`,
omp's session header and OpenCode's session `directory`. The route is
recorded as an assignment, like a `memory_use` call, so a rescan files
nothing back into `main` and a later `memory_use` still switches the
session. A rule applies to messages filed after it is set; a session already
in `main` keeps what it has there.

`memory_move(from_id, to_id, memory)` refiles a stretch of one session that
went to the wrong memory. The daemon carries it out when it files the call:
the messages are copied to the target and listed as moved in the source.
Message rows are never changed or deleted; readers use the view `m`, which
leaves moved messages out.

## Times

Stored in UTC; shown, and grouped into days (`day`, `--on`, the days line of
`recall`), in the local zone: `HIPPO2_TZ`, else the system's.

## Layout

- `$HIPPO2_HOME/memories/NAME.db`: one memory.
- `$HIPPO2_HOME/state.db`: log offsets, and the append-only events:
  `assignments` (memory_use) and `moves` (memory_move).

The MCP server opens memories read-only for each call. WAL lets readers run
beside the daemon's single writer, so there is no socket protocol, and a
reader needs only read access to the files.

## Backfill

`hippo2 backfill /srv/storage/hippo` imports, once, the harness records the
old hippo store holds for sessions whose live logs are gone (on Water:
Claude Code Jul 14 to Oct 12, Muse Oct 12 to Nov 4, seven Codex sessions).
A session hippo2 holds from a live log is left alone; rows are deduplicated
by uid and by (session, second, kind, text), so a rerun adds nothing.
Sessions in the store's `offrecord.jsonl` are never imported.

## Install

NixOS, from this flake:

    imports = [ hippo2.nixosModules.default ];
    services.hippo2 = {
      enable = true;
      user = "bridge";          # whose harness logs are read; the service runs as this account
      readers = [ "bridge" ];   # accounts that run `hippo2 mcp`
      # Scripted evaluation runs file apart from the conversation.
      directoryMemories = {
        "/home/bridge/ark/hippo-climb" = "trial";
        "/tmp" = "trial";
      };
    };

This runs `hippo2 serve` as `user`, with the memories in `/var/lib/hippo2`
(owner `user`, group `hippo2`, folder 0750, files 0640), the home mounted
read-only and only `/var/lib/hippo2` writable. The `hippo2` on the system
path finds those memories with no setting.

Access it needs, and why it runs as the logs' owner rather than as its own
account in a shared group: Claude Code writes its logs 0600 and OpenCode
its database 0600, so only their owner can read them. It also reads Codex,
omp and Muse logs under the same home, and Libri's stores
(`/srv/storage/hippo` and Libri's state folder) where `/etc/libri/libri.toml`
names them. Accounts in `readers` join the group `hippo2` and get read
access to the memories, which is all `hippo2 mcp` needs.

MCP configuration, per harness:

- Claude Code: `claude mcp add --scope user hippo2 -- hippo2 mcp`
- Codex, in `~/.codex/config.toml`:

      [mcp_servers.hippo2]
      command = "hippo2"
      args = ["mcp"]

- omp, in a project's `.omp/mcp.json`:

      {"mcpServers": {"hippo2": {"command": "hippo2", "args": ["mcp"]}}}

Elsewhere: `nix build` (or `cargo build --release`), run `hippo2 serve` as
the account that owns the logs, and point `HIPPO2_HOME` at the same folder
for `hippo2 mcp`.

## Evaluation

`evaluation/`: converts the hippo-climb store and compares hippo2's first
search with the prototype's on the question banks, no model.
