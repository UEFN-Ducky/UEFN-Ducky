"""A big project, replayed: what Ducky holds while 12 agents work side by side for hundreds of steps.

The real Ducky-Backend starts its real plugin host (the Python under ``ducky_app``) on an isolated
data folder. Only the agents' CLI is a stub: a small Python program that prints tool calls with
results of 1 to 40 KB and really edits a 200 KB file every 40th step. Turns start with
``send_message``, as from a window, so saves, file changes, events and the chat list are the app's own.

The agents work in two rounds in the same processes, each round in chats of its own with the same
sizes: a leak shows as more memory after round two than after round one.

Meanwhile one window polls events, reads the chat list (300 chats), the round's first five chats
(one with 50 MB of history) and three plans of 400 steps, again and again.

Read every 10 s: private MB of the host and the backend, bytes written to disk, and how long each
database write of the host waited for the write lock (every write; the perf log's ``db_write`` rows
are only those of 500 ms and more, so their middle is far higher). One line at the end says the
numbers beside the last release's (``big_project_last.json``).

As a program, for a repair's own before and after::

    python -m tests.perf.test_big_project [--minutes 5] [--steps 300] [--agents 12] [--trace] [--keep NAME]

``DUCKY_BACKEND_EXE`` names the backend; a ``Ducky-Launcher.exe`` runs as ``--backend``, the shipped
path (its heap gives memory back, ``app/src/main.rs``). ``--keep`` writes the numbers for the next runs.
``--trace`` names the lines whose memory grew between the rounds; its own cost makes the numbers higher.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

import psutil
import pytest

from tests.perf.test_process_budgets import (
    _DUCKY_APP, BIG_PROJECT_LIMITS, PYTHON, _isolated, _tail, backend_exe, private_mb,
)

pytestmark = pytest.mark.slow

LAST = Path(__file__).with_name("big_project_last.json")
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
EDIT_EVERY = 40
EDIT_BYTES = 200_000
OPEN_CHATS = 5
# After each round's last turn: what is still held then stays. The host drops the chat texts nobody used
# every 5 minutes (heap_trim.FORGET_EVERY_S); FORGET_S is that wait in this test.
SETTLE_S = 150.0
# What stays is the middle one of this many readings, 2 s apart: the window goes on loading its chats
# (one of 50 MB, every 10 s), and a single reading can fall into such a load.
STAYS_READINGS = 15
FORGET_S = 60.0
STARTUP_S = 180.0
# Dec 27 2026: other builds took a PC's last memory, and Windows ended this run's backend and host
# with several programs beside them. That says nothing about Ducky.
ROOM_GB = 2.0 if os.environ.get("GITHUB_ACTIONS") else 6.0


# On Linux the backend's size says little about a leak: glibc keeps what is freed, and that store
# reaches its full size in the first round or in a later one.
# WSL, Dec 28 2026: 223, 259, 264, 263, 264, 264 MB after six rounds, with 25 to 27 in use after
# each; another run 213, 256, 321 (+108). Windows gives freed memory back: the same code's leak
# shows there, within the limit of 30.
LIMITS = {**BIG_PROJECT_LIMITS, **({"backend_round_mb": 120} if sys.platform == "linux" else {})}


@dataclass(frozen=True)
class Shape:
    minutes: float = 5.0  # of one round, as the steps
    steps: int = 300
    rounds: int = 2
    agents: int = 12
    chats: int = 300
    history_mb: int = 50
    plans: int = 3
    plan_steps: int = 400
    every_s: float = 10.0


# The same project in less time: a step a second per agent, on a PC and on GitHub.
ON_GITHUB = Shape(minutes=2.0, steps=120)


@dataclass(frozen=True)
class Numbers:
    host_start: float
    host_peak: float
    host_after: list[float]  # after each round
    backend_peak: float
    backend_after: list[float]
    disk_mb_s: float  # while the agents work
    wait_ms: float  # the middle one of all database writes of the host
    wait_p95_ms: float
    writes: int

    @property
    def host_growth(self) -> float:
        return self.host_after[-1] - self.host_start

    @property
    def host_round(self) -> float:
        return self.host_after[-1] - self.host_after[0]

    @property
    def backend_round(self) -> float:
        return self.backend_after[-1] - self.backend_after[0]

    def over(self) -> list[str]:
        """Each limit this run broke, in words."""
        limit = LIMITS
        checks = (
            (self.host_peak, limit["host_mb"], "the plugin host held {:.0f} MB (limit {:.0f})"),
            (self.host_round, limit["host_round_mb"], "the plugin host kept {:+.0f} MB more after the last round than after the first (limit {:.0f})"),
            (self.host_growth, limit["host_growth_mb"], "the plugin host kept {:+.0f} MB after its turns (limit {:.0f})"),
            (self.backend_peak, limit["backend_mb"], "the backend held {:.0f} MB (limit {:.0f})"),
            (self.backend_round, limit["backend_round_mb"], "the backend kept {:+.0f} MB more after the last round than after the first (limit {:.0f})"),
            (self.disk_mb_s, limit["disk_mb_s"], "{:.1f} MB/s went to disk (limit {:.0f})"),
            (self.wait_ms, limit["wait_ms"], "a database write waited {:.0f} ms (limit {:.0f})"),
        )
        return [words.format(value, most) for value, most, words in checks if value > most]

    def line(self) -> str:
        def held(after: list[float]) -> str:
            return " -> ".join(f"{mb:.0f}" for mb in after)

        return (f"host {self.host_peak:.0f} MB at its peak, start {self.host_start:.0f}, after each round {held(self.host_after)} "
                f"({self.host_growth:+.0f}), backend {self.backend_peak:.0f} at its peak, after each round {held(self.backend_after)}, "
                f"disk {self.disk_mb_s:.1f} MB/s, wait {self.wait_ms:.0f} ms (p95 {self.wait_p95_ms:.0f}, {self.writes} writes)")


# ── the stub agent ───────────────────────────────────────────────────────────────────────

# argv: steps, seconds for all of them, the file it edits, a seed. One JSON event a line.
_CLI = r"""
import json, random, sys, time
steps, seconds, target, rng = int(sys.argv[1]), float(sys.argv[2]), sys.argv[3], random.Random(sys.argv[4])
words = ["".join(rng.choice("abcdefghijklmnopqrstuvwxyz_") for _ in range(rng.randint(2, 11))) for _ in range(4000)]
def text(size):
    out, n = [], 0
    while n < size:
        line = " " * (4 * rng.randint(0, 3)) + " ".join(rng.choice(words) for _ in range(rng.randint(3, 12))) + "\n"
        out.append(line); n += len(line)
    return "".join(out)[:size]
def say(event):
    sys.stdout.write(json.dumps(event) + "\n"); sys.stdout.flush()
began = time.monotonic()
for i in range(steps):
    if i % 5 == 0:
        say({"type": "thinking", "text": text(400)})
    if i % 40 == 39:
        call = {"id": f"c{i}", "name": "Edit", "arguments": {"file_path": target}}
        say({"type": "tool", "tool": call})
        with open(target, encoding="utf-8", newline="") as fh:
            old = fh.read()
        at = rng.randrange(0, len(old) - 3000)
        with open(target, "w", encoding="utf-8", newline="") as fh:
            fh.write(old[:at] + text(2000) + old[at + 2000:])
        result = "The file was changed."
    else:
        name, args = rng.choice((("Read", {"file_path": f"docs/{rng.randint(1, 400)}.md"}), ("Grep", {"pattern": rng.choice(words)}),
                                 ("mcp__uefn__skill_search", {"query": rng.choice(words)})))
        call = {"id": f"c{i}", "name": name, "arguments": args}
        say({"type": "tool", "tool": call})
        result = text(rng.randint(1024, 40 * 1024))
    say({"type": "tool_done", "tool": {**call, "status": "success", "result": result}})
    if i % 10 == 9:
        say({"type": "text", "text": text(200)})
    time.sleep(max(0.0, began + (i + 1) * seconds / steps - time.monotonic()))
"""

_PLUGIN = {
    "id": "big-project-cli", "kind": "plugin", "version": "1.0.0", "label": "Big project CLI", "min_app_version": "1.0.0",
    "default_enabled": True, "contributes": {"llm.coding_agents": [{"id": "codex", "label": "Stub CLI"}]},
}

# The plugin that stands in for a gateway plugin: it runs the stub and hands its events on, as a
# real adapter does (the reply's blocks share the events' texts). It also counts, for the test,
# each database write's wait and the bytes the host writes to its pipe (Windows counts both a
# pipe's and a file's bytes as written).
_ADAPTER = r'''
import json, os, subprocess, sys, threading, time
from types import SimpleNamespace

import psutil

from backend.agent.coding_agents.base import CodingAgentLaunchResult
from backend.store import db
from frontend import heap_trim

with open(os.environ["DUCKY_BIG_PROJECT"], encoding="utf-8") as fh:
    PLAN = json.load(fh)
_lock, _waits, _piped = threading.Lock(), [], [0]
_traced = []
if PLAN["trace"]:
    import tracemalloc

    tracemalloc.start(6)


def _grown():
    """The code whose memory grew most since the last time this was asked."""
    now = tracemalloc.take_snapshot().filter_traces([tracemalloc.Filter(False, tracemalloc.__file__)])
    rows = now.compare_to(_traced[-1], "traceback")[:12] if _traced else []
    _traced[:] = [now]
    return [{"mb": round(row.size_diff / 1048576, 2), "count": row.count_diff, "at": ["/".join(str(frame).replace("\\", "/").split("/")[-2:]) for frame in row.traceback]} for row in rows]


_me, _charged, _wrote_by = psutil.Process(), [0], {}


def _charge(who):
    """The bytes this process wrote since the last call go to *who* (near enough: writes take turns)."""
    with _lock:
        total = _me.io_counters().write_bytes - (_piped[0] if sys.platform == "win32" else 0)
        row = _wrote_by.setdefault(who, [0, 0])
        row[0] += total - _charged[0]
        row[1] += 1
        _charged[0] = total


def _note(wait_local, wait_sqlite, held, caller):
    with _lock:
        _waits.append(round((wait_local + wait_sqlite) * 1000, 2))
    _charge(caller)


_checkpoint = db.checkpoint_passive


def _counted_checkpoint(path):
    _charge("between writes")
    _checkpoint(path)
    _charge("SQLite's checkpoint")


db.checkpoint_passive = _counted_checkpoint


db.WRITE_TRACE_S, db._note_slow_write = -1.0, _note
if hasattr(heap_trim, "FORGET_EVERY_S"):
    heap_trim.FORGET_EVERY_S = PLAN["forget_s"]


class _Counted:
    def __init__(self, out):
        self.out = out

    def write(self, text):
        _piped[0] += len(text)
        return self.out.write(text)

    def flush(self):
        self.out.flush()


def _count_pipe():
    host = getattr(sys.modules.get("__main__"), "Host", None)
    send = host.send

    def counted(self, row):
        if not isinstance(self.out, _Counted):
            self.out = _Counted(self.out)
        send(self, row)

    host.send = counted


def _tell():
    while True:
        time.sleep(2.0)
        with _lock:
            waits, _waits[:] = list(_waits), []
            by = {who: list(row) for who, row in _wrote_by.items()}
        with open(PLAN["counts"], "a", encoding="utf-8") as fh:
            fh.write(json.dumps({"t": time.time(), "waits": waits, "piped": _piped[0], "by": by}) + "\n")
        if os.path.exists(PLAN["counts"] + ".ask"):
            os.remove(PLAN["counts"] + ".ask")
            from frontend.memory_report import report

            said = json.dumps({**report(collect=False, top=12), "grown": _grown() if PLAN["trace"] else []}, default=str)
            with open(PLAN["counts"] + ".new", "w", encoding="utf-8") as fh:
                fh.write(said)
            os.replace(PLAN["counts"] + ".new", PLAN["counts"] + ".report")


_count_pipe()
threading.Thread(target=_tell, daemon=True).start()


class Adapter:
    label = "Stub CLI"
    capabilities = SimpleNamespace(resume=True, supported_modes=("agent",))

    def detect(self, *_a, **_kw):
        return SimpleNamespace(available=True, status="ok", version="1")

    def launch(self, *, push, conv_id, **_kw):
        steps, seconds = PLAN["turns"].get(conv_id, (3, 1.0))
        cli = subprocess.Popen([sys.executable, "-c", PLAN["cli"], str(steps), str(seconds), PLAN["files"].get(conv_id, ""), conv_id],
                               stdout=subprocess.PIPE, text=True, encoding="utf-8", creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        blocks = []
        for line in cli.stdout:
            event = json.loads(line)
            push(event)
            if event["type"] == "tool_done":
                tool = event["tool"]
                blocks.append({"type": "tool_call", "id": tool["id"], "name": tool["name"], "arguments": tool["arguments"],
                               "status": "success", "result": {"ok": True, "data": tool["result"], "hint": ""}})
            elif event["type"] in ("thinking", "text"):
                blocks.append({"type": event["type"], "text": event["text"]})
        code = cli.wait()
        return CodingAgentLaunchResult(ok=code == 0, effective_mode="agent", reply_text="done", blocks=blocks,
                                       upstream_session_id="s-" + conv_id, streamed=True)


def register(api):
    api.register_coding_agent("codex", Adapter)
'''

# The chats, plans and settings, written before the app starts. argv: a JSON file.
_SEED = r"""
import json, random, sys, threading
from pathlib import Path

plan = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
failed = []

def seed():
    from backend.store.repos import chats, plans
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats import store

    settings = PanelSettings.load()
    settings.uefn_project_root = plan["project"]
    settings.save()
    store._repo()
    rng = random.Random(7)
    words = ["".join(rng.choice("abcdefghijklmnopqrstuvwxyz") for _ in range(rng.randint(2, 11))) for _ in range(4000)]
    corpus = " ".join(rng.choice(words) for _ in range(400_000))

    def cut(size):
        at = rng.randrange(0, len(corpus) - size)
        return corpus[at:at + size]

    def history(size):
        rows, held, n = [], 0, 0
        while held < size:
            blocks = []
            for k in range(10):
                data = cut(rng.randint(1_000, 40_000))
                held += len(data)
                blocks.append({"type": "tool_call", "id": f"h{n}-{k}", "name": "Read", "arguments": {"path": f"a/{k}.py"},
                               "status": "success", "result": {"ok": True, "data": data, "hint": ""}})
            rows.append({"role": "user", "content": f"step {n}", "text": f"step {n}", "ts": 1.0 + n})
            rows.append({"role": "assistant", "content": "ok", "text": "ok", "ts": 1.5 + n, "coding_agent": "codex",
                         "run_id": f"old-{n}", "blocks": blocks})
            n += 1
        return rows

    for i, chat in enumerate(plan["chats"]):
        doc = {"id": chat["id"], "title": chat["id"], "folder_id": "", "created": 1.0 + i, "updated": 2.0 + i, "sort_order": float(i),
               "coding_agent": "codex", "model": "gpt-5.5", "provider": ""}
        chats.conv_save("_no_project", doc, messages=history(chat["bytes"]))
    for key, count in plan["plans"].items():
        steps = [{"id": f"{key}-{i}", "content": f"Step {i}: " + cut(50), "status": "pending", "kind": "step",
                  "body_markdown": cut(900), "children": []} for i in range(count)]
        parts = [{"id": f"{key}-part-{i}", "content": f"Part {i}", "status": "pending", "kind": "subplan", "body_markdown": "",
                  "children": steps[i:i + 20]} for i in range(0, count, 20)]
        plans.plan_put("_no_project", key, "project", {
            "id": f"plan-{key}", "kind": "project", "chat_id": key, "title": "Big project", "overview": "", "body_markdown": "",
            "status": "open", "created_at": 1.0, "updated_at": 1.0, "template_id": None, "nodes": parts})

def guarded():
    try:
        seed()
    except BaseException:
        import traceback
        failed.append(traceback.format_exc())

# on a thread, as the app's own save does: the main thread never opens the database
worker = threading.Thread(target=guarded)
worker.start()
worker.join()
sys.exit(failed[0] if failed else 0)
"""

# The steps each agent's chat really holds at the end. argv: the same JSON file.
_SAVED = r"""
import json, sys
from pathlib import Path
from backend.store.repos import chats

out = {}
for cid in (cid for agents in json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))["rounds"] for cid in agents):
    rows = (chats.conv_get(cid, with_messages=True) or {}).get("messages") or []
    last = next((m for m in reversed(rows) if m.get("role") == "assistant"), {})
    calls = [b for b in last.get("blocks") or [] if b.get("type") == "tool_call"]
    out[cid] = [len(calls), sum(bool(b.get("file_edit")) for b in calls), str(last.get("error") or "")]
print(json.dumps(out))
"""


# ── the app under test ───────────────────────────────────────────────────────────────────


def _room_gb() -> float:
    """What Windows can still promise to programs (its commit limit less what is taken)."""
    if sys.platform != "win32":
        return psutil.virtual_memory().available / 1024**3
    import ctypes

    class Status(ctypes.Structure):
        _fields_ = [("size", ctypes.c_uint32), ("load", ctypes.c_uint32)] + [
            (name, ctypes.c_uint64) for name in ("physical", "physical_free", "commit", "commit_free", "space", "space_free", "more")]

    status = Status(size=ctypes.sizeof(Status))
    ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status))
    return status.commit_free / 1024**3


def _private(pid: int) -> float:
    if sys.platform == "win32":
        return private_mb(pid)
    return psutil.Process(pid).memory_full_info().uss / (1024 * 1024)


class App:
    """The backend with its plugin host, and the calls a window makes."""

    def __init__(self, tmp: Path, env: dict[str, str], exe: Path) -> None:
        self.log, self.data = tmp / "backend.log", Path(env["LOCALAPPDATA"]) / "UEFN-Ducky"
        self._out = open(self.log, "wb")  # noqa: SIM115 — closed by stop()
        lead = ["--backend"] if "Launcher" in exe.name else []
        self.proc = subprocess.Popen([str(exe), *lead, "--port", "0"], cwd=str(tmp), env=env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=self._out, creationflags=NO_WINDOW)
        try:
            hello = json.loads(self.proc.stdout.readline() or b"{}")
            assert hello.get("port"), f"the backend said no hello:\n{_tail(self.log)}"
            self.port = int(hello["port"])
        except BaseException:
            self.stop()
            raise
        threading.Thread(target=self._drain, daemon=True).start()
        self._local = threading.local()
        self._conns: list[http.client.HTTPConnection] = []  # every thread's: stop() closes them

    def _drain(self) -> None:
        for _ in self.proc.stdout:
            pass

    def request(self, method: str, path: str, body: Any = None) -> Any:
        """One call on this thread's kept-alive connection."""
        conn = getattr(self._local, "conn", None)
        if conn is None:
            conn = self._local.conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=120)
            self._conns.append(conn)
        headers = {"content-type": "application/json", "host": "127.0.0.1"}
        try:
            headers["x-ducky-local-secret"] = (self.data / "run" / "local_secret").read_text(encoding="utf-8").strip()
        except OSError:
            pass
        try:
            conn.request(method, path, None if body is None else json.dumps(body), headers)
            reply = conn.getresponse()
            raw = reply.read()
        except BaseException as exc:
            conn.close()
            self._local.conn = None
            time.sleep(1.0)
            code = self.proc.poll()
            if code is not None and isinstance(exc, OSError):  # not a limit: the run itself broke
                raise RuntimeError(f"the backend ended by itself (exit {code & 0xFFFFFFFF:#x}):\n{_tail(self.log)}") from exc
            raise
        assert reply.status == 200, f"{path}: {reply.status} {raw[:500]!r}"
        return json.loads(raw)

    def call(self, name: str, *args: Any) -> Any:
        reply = self.request("POST", f"/__panel_api/{name}", {"args": list(args)})
        assert reply.get("ok") is not False, f"{name}: {str(reply)[:500]}"
        return reply.get("result")

    def host(self) -> psutil.Process | None:
        """The plugin host: this backend's own child."""
        for child in psutil.Process(self.proc.pid).children():
            try:
                if "--plugin-host" in child.cmdline():
                    return child
            except psutil.Error:
                continue
        return None

    def stop(self) -> None:
        """Ends this backend and only its own descendants."""
        try:
            owned = psutil.Process(self.proc.pid).children(recursive=True)
        except psutil.Error:
            owned = []
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=10)
        for child in owned:
            try:
                child.kill()
            except psutil.Error:
                pass
        self.proc.stdout.close()
        self._out.close()
        for conn in getattr(self, "_conns", []):  # none yet when the start failed
            conn.close()


class Window(threading.Thread):
    """Repeats one of the window's calls until told to stop; the first failure is kept."""

    def __init__(self, stop: threading.Event, every_s: float, work: Any) -> None:
        super().__init__(daemon=True)
        self.stop_event, self.every_s, self.work = stop, every_s, work
        self.error: BaseException | None = None
        self.start()

    def run(self) -> None:
        while not self.stop_event.is_set():
            try:
                self.work()
            except Exception as exc:  # noqa: BLE001 — replay() raises it
                if not self.stop_event.is_set():
                    self.error = self.error or exc
                return
            self.stop_event.wait(self.every_s)


def _python(code: str, env: dict[str, str], *args: str) -> str:
    done = subprocess.run([PYTHON, "-c", code, *args], cwd=str(_DUCKY_APP), env=env, capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=900, creationflags=NO_WINDOW)
    assert done.returncode == 0, f"{done.stdout[-1000:]}\n{done.stderr[-3000:]}"
    return done.stdout


def _wait(check: Any, seconds: float, what: str) -> Any:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if got := check():
            return got
        time.sleep(0.5)
    raise AssertionError(f"not within {seconds:.0f} s: {what}")


def _lay_out(tmp: Path, shape: Shape) -> tuple[dict[str, Any], Path]:
    """The project folder, the stub plugin and what the seed and the stub are told."""
    rounds = [[f"agent-{r}-{i:02}" for i in range(shape.agents)] for r in range(shape.rounds)]
    agents = [cid for of_round in rounds for cid in of_round]
    project = tmp / "project"
    files = {}
    for cid in agents:
        file = project / "src" / f"{cid}.txt"
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text((f"{cid}: a line of the file it edits\n" * EDIT_BYTES)[:EDIT_BYTES], encoding="utf-8", newline="")
        files[cid] = str(file)
    others = [f"chat-{i:03}" for i in range(shape.chats - len(agents))]
    plan = {
        "rounds": rounds,
        "project": str(project), "cli": _CLI, "counts": str(tmp / "counts.jsonl"), "files": files,
        "turns": {cid: [shape.steps, shape.minutes * 60] for cid in agents},
        "chats": [{"id": cid, "bytes": (shape.history_mb if i % shape.agents == 0 else 1) * 1024 * 1024} for i, cid in enumerate(agents)]
        + [{"id": cid, "bytes": 20_000} for cid in others],
        # Not an agent's own: Ducky starts a chat again whose turn ended with open steps in its plan.
        "plans": {others[1 + i]: shape.plan_steps for i in range(shape.plans)},
    }
    plugin = tmp / "UEFN-Ducky" / "uefn_plugins" / _PLUGIN["id"]
    (plugin / "backend").mkdir(parents=True)
    (plugin / "plugin.json").write_text(json.dumps(_PLUGIN), encoding="utf-8")
    (plugin / "backend" / "__init__.py").write_text(_ADAPTER, encoding="utf-8")
    where = tmp / "big_project.json"
    where.write_text(json.dumps(plan), encoding="utf-8")
    return plan, where


def _counts(plan: dict[str, Any]) -> list[dict[str, Any]]:
    try:
        lines = Path(plan["counts"]).read_text(encoding="utf-8").splitlines()
    except OSError:
        return []
    return [json.loads(line) for line in lines if line.endswith("}")]


def _who_holds(plan: dict[str, Any]) -> None:
    """Prints what the host still holds, by its own memory report."""
    Path(plan["counts"] + ".ask").touch()
    told = Path(plan["counts"] + ".report")
    told.unlink(missing_ok=True)
    _wait(told.is_file, 300, "the host's memory report")
    said = json.loads(told.read_text(encoding="utf-8"))
    native, python = said.get("native") or {}, said.get("python_heap") or {}
    print(f"  Windows heap {native.get('heaps_allocated_mb')} MB used, {native.get('heap_free_mb')} free; "
          f"Python's blocks {python.get('used_mb')} used, {python.get('free_mb')} free")
    for row in (said.get("containers") or {}).get("top", []):
        print(f"  holds {row['mb']:>6} MB  {row['name']} ({row['type']}, {row['len']})", flush=True)
    for row in said.get("grown", []):
        print(f"  grew {row['mb']:+} MB ({row['count']:+})  " + "  <  ".join(reversed(row["at"])), flush=True)


def _to_disk(host: psutil.Process, backend: psutil.Process, plan: dict[str, Any]) -> tuple[int, int]:
    """Bytes the host and the backend have written to files so far."""
    piped = _counts(plan)[-1]["piped"] if sys.platform == "win32" else 0
    return host.io_counters().write_bytes - piped, backend.io_counters().write_bytes


def replay(tmp: Path, exe: Path, shape: Shape, trace: bool = False) -> Numbers:
    """The whole run on the code in ``ducky_app`` and the backend *exe*; its numbers."""
    env = _isolated(tmp, exe, UEFN_DUCKY_SHARED_MCP_SLOT="94", DUCKY_PLUGIN_PYTHON=PYTHON, DUCKY_APP_DIR=str(_DUCKY_APP),
                    DUCKY_PLUGIN_HOST="rust")
    plan, where = _lay_out(tmp, shape)
    # A file: the turns of many rounds are longer than Windows lets one environment variable be.
    stub = tmp / "stub.json"
    stub.write_text(json.dumps({"forget_s": FORGET_S, "trace": trace, **{k: plan[k] for k in ("cli", "counts", "files", "turns")}}), encoding="utf-8")
    env["DUCKY_BIG_PROJECT"] = str(stub)
    began = time.monotonic()
    _python(_SEED, env, str(where))
    print(f"\n{shape}\nseeded {shape.chats} chats in {time.monotonic() - began:.0f} s", flush=True)
    app, stop = App(tmp, env, exe), threading.Event()
    windows: list[Window] = []
    try:
        # The first turn imports the runner and its helpers: the start is read after it.
        app.call("send_message", "chat-000", "warm up", "agent", "gpt-5.5")
        host = _wait(app.host, STARTUP_S, "the plugin host")
        _wait(lambda: _counts(plan), STARTUP_S, "the stub plugin")
        _wait(lambda: not app.call("list_running_agents"), STARTUP_S, "the first turn's end")
        open_chats = plan["rounds"][0][:OPEN_CHATS]
        app.call("list_all_conversations")
        time.sleep(10.0)
        host_start = _private(host.pid)

        cursor = [0]

        def events() -> None:
            cursor[0] = app.request("GET", f"/__panel_events?since={cursor[0]}")["cursor"]

        def plans() -> None:
            for key in plan["plans"]:
                assert app.call("get_plan", key), key

        def chats() -> None:
            for cid in list(open_chats):
                app.call("load_messages", cid)

        windows = [Window(stop, 0.0, events), Window(stop, 3.0, lambda: app.call("list_all_conversations")),
                   Window(stop, 2.0, plans), Window(stop, 10.0, chats)]
        backend, first = psutil.Process(app.proc.pid), time.monotonic()
        rows: list[tuple[float, float]] = []

        def read(began: float, wrote: tuple[int, int]) -> tuple[int, int]:
            """One line of numbers; the bytes to disk since *began*, by the host and by the backend."""
            if (room := _room_gb()) < ROOM_GB:
                raise RuntimeError(f"no verdict: only {room:.1f} GB of this PC's memory are left, the run ends to keep out of the way")
            rows.append((_private(host.pid), _private(app.proc.pid)))
            now, took = _to_disk(host, backend, plan), max(time.monotonic() - began, 1.0)
            disk = (now[0] - wrote[0], now[1] - wrote[1])
            waits = [w for row in _counts(plan)[-6:] for w in row["waits"]]
            print(f"{time.monotonic() - first:5.0f} s  host {rows[-1][0]:5.0f} MB  backend {rows[-1][1]:5.0f} MB  "
                  f"disk {sum(disk) / 1048576 / took:5.2f} MB/s (host {disk[0] / 1048576:.0f} MB, backend {disk[1] / 1048576:.0f})  "
                  f"wait {statistics.median(waits) if waits else 0:5.0f} ms", flush=True)
            return disk

        host_after: list[float] = []
        backend_after: list[float] = []
        waits: list[float] = []
        worked_s, disk_bytes = 0.0, 0
        limit = shape.minutes * 60 * 2 + 300  # an overloaded host falls behind its agents
        for number, agents in enumerate(plan["rounds"], 1):
            print(f"round {number}", flush=True)
            open_chats[:] = agents[:OPEN_CHATS]
            began, turns_at, wrote = time.monotonic(), time.time(), _to_disk(host, backend, plan)
            for cid in agents:
                app.call("send_message", cid, "Build the next part", "agent", "gpt-5.5")
            disk = (0, 0)
            while running := app.call("list_running_agents"):
                assert app.proc.poll() is None and host.is_running(), f"a process ended:\n{_tail(app.log)}"
                assert time.monotonic() - began < limit, f"{len(running)} turns still ran after {limit:.0f} s"
                time.sleep(shape.every_s)
                disk = read(began, wrote)
            worked_s, disk_bytes = worked_s + time.monotonic() - began, disk_bytes + sum(disk)
            turns_end = time.time()
            time.sleep(SETTLE_S)
            read(began, wrote)
            stays: list[tuple[float, float]] = []
            for _ in range(STAYS_READINGS):
                stays.append((_private(host.pid), _private(app.proc.pid)))
                time.sleep(2.0)
            for name, after, seen in zip(("host", "backend"), (host_after, backend_after), zip(*stays)):
                after.append(statistics.median(seen))
                print(f"  the {name} stays at {after[-1]:.0f} MB: " + " ".join(f"{mb:.0f}" for mb in seen), flush=True)
            waits += [w for row in _counts(plan) if turns_at <= row["t"] <= turns_end + 5 for w in row["waits"]]
            # Its own cost stays out of the numbers: between the rounds it is asked only with --trace.
            if trace or number == shape.rounds:
                _who_holds(plan)
        stop.set()
        broken = [w.error for w in windows if w.error]
        assert not broken, f"a window's call failed: {broken}"
        assert waits, "no database write was counted"
        for who, (size, times) in sorted(_counts(plan)[-1]["by"].items(), key=lambda row: -row[1][0])[:8]:
            print(f"  the host wrote {size / 1048576:6.1f} MB in {times} times: {who}", flush=True)
        for file in sorted(app.data.rglob("*.db*")):
            print(f"  {file.name}: {file.stat().st_size / 1048576:.0f} MB", flush=True)
        saved = json.loads(_python(_SAVED, env, str(where)).strip().splitlines()[-1])
        want = [shape.steps, shape.steps // EDIT_EVERY, ""]
        assert all(got == want for got in saved.values()), f"steps, edits and error saved, not {want}: {saved}\n{_tail(app.log)}"
        waits.sort()
        return Numbers(
            host_start=host_start, host_peak=max(r[0] for r in rows), host_after=host_after,
            backend_peak=max(r[1] for r in rows), backend_after=backend_after,
            disk_mb_s=disk_bytes / 1048576 / worked_s, wait_ms=statistics.median(waits),
            wait_p95_ms=waits[int(len(waits) * 0.95)], writes=len(waits),
        )
    finally:
        stop.set()
        app.stop()


def report(numbers: Numbers) -> list[str]:
    """Prints this run beside the kept one; the limits it broke."""
    over = numbers.over()
    print(f"big project: {numbers.line()}: {'RED' if over else 'green'}", flush=True)
    if LAST.is_file():
        last = json.loads(LAST.read_text(encoding="utf-8"))
        print(f"big project, {last['name']}: {Numbers(**last['numbers']).line()}", flush=True)
    return over


# ── the tests ────────────────────────────────────────────────────────────────────────────


@pytest.mark.timeout(2400)
def test_twelve_agents_in_a_big_project_stay_under_the_limits(tmp_path: Path) -> None:
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built")
    over = report(replay(tmp_path, exe, ON_GITHUB if os.environ.get("GITHUB_ACTIONS") else Shape()))
    assert not over, "; ".join(over)


def test_each_limit_is_named_when_it_breaks() -> None:
    good = Numbers(host_start=80, host_peak=450, host_after=[240, 260], backend_peak=300, backend_after=[120, 125],
                   disk_mb_s=0.5, wait_ms=25, wait_p95_ms=90, writes=5000)
    assert good.over() == []
    # Dec 25 2026, the person's PC: 14 agents, the old tests green.
    seen = Numbers(**{**asdict(good), "host_peak": 1640, "host_after": [780, 1480], "backend_peak": 1030, "backend_after": [120, 250],
                      "disk_mb_s": 17, "wait_ms": 2100})
    assert len(seen.over()) == len(BIG_PROJECT_LIMITS)
    assert "+700 MB more" in seen.over()[1] and "+1400 MB" in seen.over()[2] and "RED" not in seen.line()


def test_the_kept_numbers_can_still_be_read() -> None:
    assert Numbers(**json.loads(LAST.read_text(encoding="utf-8"))["numbers"]).line()


def main() -> int:
    ask = argparse.ArgumentParser(description="Replay a big project and print what Ducky holds.")
    for name, value in asdict(Shape()).items():
        ask.add_argument(f"--{name.replace('_', '-')}", type=type(value), default=value)
    ask.add_argument("--trace", action="store_true", help="name the lines whose memory grew between the rounds")
    ask.add_argument("--keep", default="", help="write the numbers as this name's, for the next runs")
    said = vars(ask.parse_args())
    keep, trace, exe = said.pop("keep"), said.pop("trace"), backend_exe()
    if exe is None:
        raise SystemExit("DUCKY_BACKEND_EXE names no backend, and none is built here")
    with tempfile.TemporaryDirectory(prefix="ducky-big-project-", ignore_cleanup_errors=True) as tmp:
        numbers = replay(Path(tmp), exe, Shape(**said), trace)
    over = report(numbers)
    print(*over, sep="\n")
    if keep:
        LAST.write_text(json.dumps({"name": keep, "shape": said, "numbers": asdict(numbers)}, indent=1) + "\n", encoding="utf-8")
    return 1 if over else 0


if __name__ == "__main__":
    raise SystemExit(main())
