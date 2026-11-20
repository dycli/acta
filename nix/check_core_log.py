"""hippo2 as the Libri core's first add-on client (the flake's checks.core-log).

    python3 nix/check_core_log.py LIBRI HIPPO2 STAND_IN

LIBRI is the core's `libri` program and HIPPO2 is hippo2's. Claude Code is
STAND_IN, the core's stand-in for it (nix/core_claude_stand_in.py in the
Libri repository), which keeps its transcripts as the real one does, where
hippo2's own Claude Code reader finds them. hippo2 holds a
credential with the read scope alone, and follows the core's whole log with
deltas=false. The check runs turns through the core on the `claude` harness
and shows:

- every message of a core session is filed once, under the core's log, and
  none twice: not again from the Claude Code transcript of the same session,
  whose id is the session's handle;
- a session started ephemeral is filed neither from the log nor from its
  transcript;
- a child's report of its turn is filed under its parent as a `report`
  naming the child, not as the person's words and not as a second copy of
  the child's last message; and what the child sends its parent as a
  session is filed as `from`, naming the child;
- a Claude Code session run outside the core is still filed from its
  transcript, so the reader of transcripts was running throughout;
- hippo2 killed in the middle and started again, and the daemon stopped and
  started again while hippo2 runs, leave no message out and file none twice;
- hippo2 started with its cursor deleted, as by a stop between the
  memories' commit and the cursor's, reads the whole log again to the same
  cursor and files nothing twice;
- the credential cannot start a session: the read scope reads only;
- with the check's folder gone, no holder or driver is left running.

Nothing here reads or starts anything outside the folder it makes: HOME,
hippo2's home, the core's folders and Claude Code's are all in it.
"""

import json
import os
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
from collections import Counter
from http.client import HTTPConnection
from pathlib import Path

LIBRI, HIPPO2, STAND_IN = sys.argv[1], sys.argv[2], sys.argv[3]
# Short, for the sockets under it.
ROOT = Path(tempfile.mkdtemp(prefix="h2-"))
SHORT = "Reply with the single word OK, and nothing else."
SETTLE = 30

failures = []


def ok(condition, message):
    if not condition:
        failures.append(message)
        print(f"FAILED: {message}", flush=True)
    return condition


class UnixConnection(HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=30)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(self.path)


home = ROOT / "home"
claude_config = ROOT / "claude"
runtime = ROOT / "r"
data = ROOT / "d"
hippo_home = ROOT / "hippo2"
bin = ROOT / "bin"
work = ROOT / "work"
for folder in (home, claude_config, hippo_home, bin, work):
    folder.mkdir()
claude = bin / "claude"
claude.write_text(f'#!/bin/sh\nexec {sys.executable} {STAND_IN} "$@"\n')
claude.chmod(0o755)

base = {
    **{k: v for k, v in os.environ.items() if not k.startswith(("HIPPO2_", "LIBRI_", "CLAUDE_"))},
    "HOME": str(home),
    "PATH": f"{bin}:{os.environ['PATH']}",
    "CLAUDE_CONFIG_DIR": str(claude_config),
}
core_env = {**base, "LIBRI_RUNTIME_DIR": str(runtime), "LIBRI_DATA_DIR": str(data)}
token_file = hippo_home / "libri-core.token"
hippo_env = {
    **base,
    "HIPPO2_HOME": str(hippo_home),
    "HIPPO2_TZ": "UTC",
    "HIPPO2_CLAUDE_PROJECTS": str(claude_config / "projects"),
    "HIPPO2_LIBRI_CONFIG": str(ROOT / "no-libri.toml"),
    "HIPPO2_LIBRI_CORE_SOCKET": str(runtime / "client.sock"),
    "HIPPO2_LIBRI_CORE_TOKEN_FILE": str(token_file),
    # Only the readers whose logs this check makes.
    "HIPPO2_OFF": "codex,omp,opencode,muse,libri",
}


def libri(*args, timeout=120):
    done = subprocess.run(
        [LIBRI, "--json", *args], env=core_env, stdin=subprocess.DEVNULL, capture_output=True, text=True,
        timeout=timeout,
    )
    if done.returncode != 0:
        raise SystemExit(f"libri {' '.join(args)}: exit {done.returncode}\n{done.stderr}\n{logs()}")
    return done.stdout


class Program:
    """A long-running program of the check, with its log."""

    def __init__(self, name, command, env):
        self.name, self.command, self.env = name, command, env
        self.process = None
        self.starts = 0

    def start(self):
        self.starts += 1
        log = open(ROOT / f"{self.name}-{self.starts}.log", "w")
        self.process = subprocess.Popen(
            self.command, env=self.env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True
        )

    def stop(self, sig=signal.SIGTERM):
        if self.process and self.process.poll() is None:
            self.process.send_signal(sig)
            self.process.wait(30)


# Holders need no scope of the host's service manager here.
daemon = Program("daemon", [LIBRI, "daemon", "--no-holder-scope"], core_env)
hippo2 = Program("hippo2", [HIPPO2, "serve", "--interval", "0.2"], hippo_env)


def stray(pid):
    """Whether a process is one this check started, by its folder."""
    try:
        cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        environ = Path(f"/proc/{pid}/environ").read_bytes()
    except OSError:
        return False
    return int(pid) != os.getpid() and str(ROOT).encode() in cmdline + environ


def strays():
    return [int(pid) for pid in os.listdir("/proc") if pid.isdigit() and stray(pid)]


def logs():
    return "".join(f"--- {p.name}\n{p.read_text()[-3000:]}" for p in sorted(ROOT.glob("*.log")))


def start_daemon():
    daemon.start()
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        # A stopped daemon's socket files stay: the new one is up once both
        # answer.
        try:
            for name in ("owner.sock", "client.sock"):
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                probe.connect(str(runtime / name))
                probe.close()
            return
        except OSError:
            time.sleep(0.05)
    raise SystemExit(f"the daemon did not start\n{logs()}")


def turn(session, words):
    libri("send", "--wait", session, words)


def show(session):
    return json.loads(libri("session", "show", session))["session"]


def idle_with(session, test):
    """Waits for a session to be idle with nothing queued and an item of
    its log that passes `test`."""
    deadline = time.monotonic() + SETTLE
    while time.monotonic() < deadline:
        record = show(session)
        items = [e["item"] for e in log_events() if e["type"] == "item.completed" and e["session"] == record["id"]]
        if record["state"] == "idle" and record["queued"] == 0 and any(test(item) for item in items):
            return
        time.sleep(0.2)
    raise SystemExit(f"{session} did not settle\n{logs()}")


def session_token(session):
    """The credential the core gave a session, read from its harness's
    environment, as any command the session runs has it."""
    for pid in strays():
        try:
            environ = dict(
                entry.split(b"=", 1) for entry in Path(f"/proc/{pid}/environ").read_bytes().split(b"\0") if b"=" in entry
            )
        except OSError:
            continue
        if environ.get(b"LIBRI_SESSION") == session.encode() and b"LIBRI_TOKEN" in environ:
            return environ[b"LIBRI_TOKEN"].decode()
    raise SystemExit(f"no process of {session} holds its credential\n{logs()}")


def log_events():
    return [json.loads(line) for line in libri("events", "--no-deltas").splitlines() if line.strip()]


def by_hand(words):
    """A Claude Code session run outside the core, as a person runs one."""
    session = str(uuid.uuid4())
    line = json.dumps({"type": "user", "message": {"role": "user", "content": words}})
    subprocess.run(
        ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
         "--session-id", session],
        input=line + "\n", env=base, cwd=work, capture_output=True, text=True, timeout=60, check=True,
    )
    return session


def filed():
    """Every message hippo2 holds, from every memory: (uid, harness,
    session, kind, text)."""
    rows = []
    for db in sorted((hippo_home / "memories").glob("*.db")):
        connection = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        rows += connection.execute("select uid, harness, session, kind, text from msg").fetchall()
        connection.close()
    return rows


def expected():
    """What the core's log says hippo2 should hold: each message item of a
    session not ephemeral, as (uid, session, kind, text); and the sessions'
    records."""
    events = log_events()
    records = {}
    for e in events:
        if e["type"] in ("session.created", "session.updated"):
            records[e["record"]["id"]] = e["record"]
    messages = []
    for e in events:
        item = e.get("item")
        if e["type"] != "item.completed" or item.get("kind") != "message":
            continue
        if records[e["session"]].get("ephemeral"):
            continue
        origin = item.get("origin") or {}
        if item["role"] != "user":
            kind, text = "talk", item["text"]
        elif origin.get("kind") == "session":
            kind, text = "from", f"From the session {origin['id']}:\n\n{item['text']}"
        elif origin.get("kind") == "report":
            kind, text = "report", f"The session {origin['session']} reported the end of its turn {origin['turn']}."
        else:
            kind, text = "user", item["text"]
        messages.append((f"{item['id']}:0", e["session"], kind, text))
    return messages, records


def stored_cursor():
    """The cursor hippo2 last stored for the core, or None."""
    connection = sqlite3.connect(f"file:{hippo_home / 'state.db'}?mode=ro", uri=True)
    try:
        row = connection.execute("select cursor from core_cursors").fetchone()
    except sqlite3.OperationalError:
        row = None
    connection.close()
    return row[0] if row else None


def settled(want):
    """Waits for hippo2 to hold `want` messages from the core, or for the
    time to settle to pass."""
    deadline = time.monotonic() + SETTLE
    while time.monotonic() < deadline:
        held = {row[0].split(":", 3)[3] for row in filed() if row[1] == "libri-core"}
        if want <= held:
            return
        time.sleep(0.2)


try:
    start_daemon()
    granted = json.loads(libri("credential", "add", "hippo2", "--scope", "read"))
    token_file.write_text(granted["token"] + "\n")
    hippo2.start()

    # The read scope reads, and does nothing else.
    connection = UnixConnection(str(runtime / "client.sock"))
    connection.request(
        "POST", "/v1/sessions", body=json.dumps({"harness": "claude", "cwd": str(work)}),
        headers={"Authorization": f"Bearer {granted['token']}", "Content-Type": "application/json"},
    )
    answer = connection.getresponse()
    answer.read()
    ok(answer.status == 403, f"the read credential started a session: {answer.status}")

    outside = by_hand("A question asked outside the core.")
    libri("session", "start", "--harness", "claude", "--cwd", str(work), "--name", "kept", "First words.")
    libri("wait", "kept")
    libri("session", "start", "--harness", "claude", "--cwd", str(work), "--name", "forgotten", "--ephemeral",
          "Words to forget.")
    libri("wait", "forgotten")
    turn("kept", "Count from 1 to 5, one number per line.")

    # hippo2 killed, as it may be in the middle of a pass, with turns run
    # while it is away.
    hippo2.stop(signal.SIGKILL)
    turn("kept", "Asked while hippo2 is away.")
    turn("forgotten", "Asked while hippo2 is away, to forget.")
    hippo2.start()
    turn("kept", SHORT)

    # The daemon stopped and started again while hippo2 reads on.
    daemon.stop()
    start_daemon()
    turn("kept", "Asked after the daemon started again.")
    turn("kept", "Count from 1 to 3, one number per line.")

    # A child of kept: its turn's end comes to kept as a report, and it
    # sends to kept as a session, with the credential the core gave it.
    kept_id = show("kept")["id"]
    libri("session", "start", "--harness", "claude", "--cwd", str(work), "--name", "child", "--parent", kept_id,
          "Words for the child.")
    libri("wait", "child")
    idle_with("kept", lambda item: (item.get("origin") or {}).get("kind") == "report")
    child_id = show("child")["id"]
    connection = UnixConnection(str(runtime / "client.sock"))
    connection.request(
        "POST", f"/v1/sessions/{kept_id}/inputs", body=json.dumps({"text": "Words from the child."}),
        headers={"Authorization": f"Bearer {session_token(child_id)}", "Content-Type": "application/json"},
    )
    answer = connection.getresponse()
    answer.read()
    ok(answer.status == 202, f"the child's send to its parent: {answer.status}")
    idle_with("kept", lambda item: (item.get("origin") or {}).get("kind") == "session")

    messages, records = expected()
    settled({uid for uid, *_ in messages})
    hippo2.stop()

    # The cursor deleted, as a stop between the memories' commit and the
    # cursor's would leave it: the whole log is read again.
    last = stored_cursor()
    ok(last is not None, "hippo2 stored no cursor for the core")
    connection = sqlite3.connect(hippo_home / "state.db")
    connection.execute("delete from core_cursors")
    connection.commit()
    connection.close()
    hippo2.start()
    deadline = time.monotonic() + SETTLE
    while stored_cursor() != last and time.monotonic() < deadline:
        time.sleep(0.2)
    ok(stored_cursor() == last, f"hippo2 read the log again to {stored_cursor()}, not {last}")
    hippo2.stop()
    rows = filed()

    kept = next(r for r in records.values() if r.get("name") == "kept")
    forgotten = next(r for r in records.values() if r.get("name") == "forgotten")
    ok(kept.get("handle") and forgotten.get("handle"), f"a core session has no handle: {kept}, {forgotten}")
    # hippo2 names a message host:harness:session:id; the id is the item's.
    from_core = [(row[0].split(":", 3)[3], *row[1:]) for row in rows if row[1] == "libri-core"]
    uids = [row[0] for row in from_core]

    missing = [m for m in messages if m[0] not in uids]
    ok(not missing, f"hippo2 left out {len(missing)} of the core's {len(messages)} messages: {missing[:3]}")
    ok(len(uids) == len(set(uids)), "hippo2 filed a message of the core's log twice")
    extra = sorted(set(uids) - {m[0] for m in messages})
    ok(not extra, f"hippo2 filed from the core what is not a message the check expects: {extra[:5]}")
    ok(
        all((row[0], row[2], row[3], row[4]) in messages for row in from_core),
        "a message hippo2 filed from the core differs from the log's",
    )
    ok(
        not [row for row in rows if row[2] == kept["handle"]],
        "hippo2 filed the Claude Code transcript of a session the core runs",
    )
    ok(
        not [row for row in rows if row[2] in (forgotten["id"], forgotten["handle"])],
        "hippo2 filed an ephemeral session",
    )
    # The session's words, under either name, as often as the log has them.
    said = Counter(text for _, session, _, text in messages if session == kept["id"])
    held = Counter(row[4] for row in rows if row[2] in (kept["id"], kept["handle"]))
    ok(said == held, f"the core session's words are filed {held}, and said {said}")
    under_kept = [row for row in rows if row[1] == "libri-core" and row[2] == kept["id"]]
    reports = [row for row in under_kept if row[3] == "report"]
    ok(
        [row[4] for row in reports] and all(child_id in row[4] for row in reports),
        f"the child's reports are filed under its parent as {[row[3:] for row in reports]}",
    )
    from_child = [row for row in under_kept if row[3] == "from"]
    ok(
        [row[4] for row in from_child] == [f"From the session {child_id}:\n\nWords from the child."],
        f"the child's words to its parent are filed as {[row[3:] for row in from_child]}",
    )
    child_said = {m[3] for m in messages if m[1] == child_id and m[2] == "talk"}
    ok(
        not [row for row in under_kept if row[3] == "user" and row[4] in child_said | {"Words from the child."}],
        "a child's words are filed under its parent as the person's",
    )
    by_hand_rows = [row for row in rows if row[1] == "claude-code" and row[2] == outside]
    ok(len(by_hand_rows) == 2, f"the session outside the core is filed as {len(by_hand_rows)} messages, not 2")
    transcripts = {p.stem for p in (claude_config / "projects").glob("*/*.jsonl")}
    ok(kept["handle"] in transcripts, "the core session left no Claude Code transcript to leave out")
    print(
        f"hippo2 filed {len(from_core)} messages of {len(messages)} from the core's log, none twice, across a hippo2"
        f" kill, a daemon restart and a read from the log's start; none from the core session's transcript or the ephemeral session;"
        f" a child's {len(reports)} report and {len(from_child)} message under its parent, under their own kinds; and"
        f" {len(by_hand_rows)} from the session outside the core",
        flush=True,
    )
except SystemExit as stop:
    failures.append(str(stop))
    print(f"FAILED: {stop}", flush=True)
finally:
    hippo2.stop(signal.SIGKILL)
    daemon.stop()
    if failures:
        print(logs(), file=sys.stderr)
    # The folder gone, every holder sees its link vanish and ends.
    shutil.rmtree(ROOT, ignore_errors=True)
    deadline = time.monotonic() + 15
    while strays() and time.monotonic() < deadline:
        time.sleep(0.2)
    left = strays()
    ok(not left, f"processes left running: {left}")
    for pid in left:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

if failures:
    sys.exit(f"hippo2: {len(failures)} failed")
print("hippo2: all passed")
