"""Hundreds of each kind of call, and what the backend still holds after them.

The replays (``test_backend_memory``, ``test_big_project``) save replies and read chats, and stay
flat. A real session also makes thousands of tool calls, opens terminals and ends agents, all in
this one process. Here every group runs warm, then twice the same number of times: what grows in
BOTH halves is kept by somebody, and the growth by the number of calls says how much each leaves.

``backend.heap.used_mb`` of ``memory_report`` is read, not the process's size: it counts what is
held, whatever the heap has not given back to Windows yet.

What is held only while something runs shows in no half: ``running_turn`` and ``waiting_calls`` read
it in the middle. Both found the whole chat in memory, once for each agent and each first call.

The slow calls are made less often, to stay under 15 minutes. As a program it runs every group, or
those named (also "a running turn", "calls that wait", "pages that wait"), with ``--times`` as many calls: a group that
adds a little in both halves is told that way from a store that fills up to its limit::

    DUCKY_BACKEND_EXE=... python -m tests.perf.test_backend_calls [--times 5] [group ...]
"""

from __future__ import annotations

import argparse
import json
import os
import random
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from tests.perf import test_big_project as big
from tests.perf.test_process_budgets import _DUCKY_APP, PYTHON, _isolated, _tail, backend_exe

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="the heap's own numbers are read on Windows"),
]

CALLS = 300
WARM = 30
# What the second half of a group may add. A group with fewer calls gets the same: its calls are
# the big ones (a terminal, a turn).
KEEPS_MB = 3.0
# What a running turn may hold of its chat of HISTORY_MB: until Dec 27 2026 the whole of it, 55 MB,
# for as long as its agent worked.
TURN_HOLDS_MB = 10.0
# What one call may hold while its tool works (until Dec 27 2026 the tool catalog twice, 4 MB), and
# take at its start (then the agent's whole chat, 50 to 80 MB, until the run's first saved reply).
CALL_HOLDS_MB, CALL_STARTS_MB, WAITS_S = 2.0, 20.0, 25.0
# What one web_fetch may take, from its start until its slow page came: until Dec 27 2026 the whole chat.
PAGE_TAKES_MB, PAGE_S, PAGES = 5.0, 10.0, 5
SETTLE_S = 10.0
CHATS, PLAN_STEPS, HISTORY_MB = 80, 480, 50
AGENT, PLANNED = "agent-0-00", "chat-001"
RUN = "calls-run"


class Agent:
    """One agent's connection on the app's own channel (``mcp/frames.rs``), as its relay's."""

    def __init__(self, state: dict[str, Any], identity: dict[str, Any]) -> None:
        self.sock = socket.create_connection(("127.0.0.1", state["frames"]), timeout=120)
        self.n = 0
        self._send({"op": "hello", "token": state["token"], "identity": identity})
        assert self._read().get("op") == "hello_ok"

    def _send(self, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode()
        self.sock.sendall(struct.pack(">I", len(raw)) + raw)

    def _read(self) -> dict[str, Any]:
        def exact(size: int) -> bytes:
            parts, left = [], size
            while left:
                part = self.sock.recv(min(left, 1 << 20))
                assert part, "the backend closed the agent's connection"
                parts.append(part)
                left -= len(part)
            return b"".join(parts)

        return json.loads(exact(struct.unpack(">I", exact(4))[0]))

    def ask(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        self.n += 1
        self._send({"op": "mcp", "id": self.n, "method": method, "params": params})
        while True:
            reply = self._read()
            if reply.get("id") == self.n:
                return reply

    def tool(self, name: str, /, **arguments: Any) -> str:
        """The tool's text. A refusal fails: a call that did nothing keeps nothing."""
        result = self.ask("tools/call", {"name": name, "arguments": arguments}).get("result") or {}
        text = "".join(block.get("text", "") for block in result.get("content", []))
        assert text and not result.get("isError"), f"{name}: {text[:500] or result}"
        return text

    def close(self) -> None:
        self.sock.close()


class _Http(BaseHTTPRequestHandler):
    """One POST, answered by its server's ``said(body)``. Nothing is logged."""

    def do_POST(self) -> None:  # noqa: N802
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        answer = json.dumps(self.server.said(raw)).encode()  # type: ignore[attr-defined]
        try:
            self.send_response(200)
            for name, value in (("Content-Type", "application/json"), ("Mcp-Session-Id", "stand-in"), ("Content-Length", str(len(answer)))):
                self.send_header(name, value)
            self.end_headers()
            self.wfile.write(answer)
        except OSError:
            pass  # the caller went away: one of the things measured

    def do_GET(self) -> None:  # noqa: N802
        """A web page that takes its time."""
        time.sleep(PAGE_S)
        page = b"<html><title>Slow</title><main><p>" + b"the text of a slow page " * 40 + b"</p></main></html>"
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(page)))
            self.end_headers()
            self.wfile.write(page)
        except OSError:
            pass

    def log_message(self, *_args: Any) -> None:
        pass


class Local:
    """A server on 127.0.0.1 that answers each POST with ``said``; it can go and come back."""

    def __init__(self, said: Callable[[bytes], Any]) -> None:
        self.said, self.port, self.http = said, 0, None
        self.start()

    def start(self) -> None:
        self.http = ThreadingHTTPServer(("127.0.0.1", self.port), _Http)
        self.http.daemon_threads, self.http.block_on_close = True, False
        self.http.said = self.said  # type: ignore[attr-defined]
        self.port = self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    def stop(self) -> None:
        self.http.shutdown()
        self.http.server_close()


def connected_server(raw: bytes) -> Any:
    """An MCP server like a site's: 200 tools with long descriptions, answers of 200 KB."""
    asked = json.loads(raw or b"{}")
    method, result = asked.get("method"), {}
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "stand-in", "version": "1"}}
    elif method == "tools/list":
        field = {"type": "string", "description": "what it is for " * 10}
        result = {"tools": [{"name": name, "description": f"{name}: " + "what this tool does and when to take it " * 25,
                             "inputSchema": {"type": "object", "properties": {key: field for key in ("a", "b", "c")}}}
                            for name in ("read_page", "read_slowly", *(f"list_{n}" for n in range(198)))]}
    elif method == "tools/call":
        if asked["params"]["name"] == "read_slowly":
            time.sleep(WAITS_S if asked["params"]["arguments"]["a"] == "wait" else 1.5)
        result = {"content": [{"type": "text", "text": f"page {time.monotonic()} " + "text of a page " * 13_600}]}
    return {"jsonrpc": "2.0", "id": asked.get("id"), "result": result}


@dataclass(frozen=True)
class Group:
    work: Callable[[int], object]
    calls: int = CALLS
    side_by_side: int = 1


@dataclass(frozen=True)
class Row:
    name: str
    calls: int
    first: float
    second: float
    seconds: float
    private: float = 0.0
    unnamed: float = 0.0  # held by no store the report knows

    def grows(self) -> bool:
        return self.second >= KEEPS_MB

    def line(self) -> str:
        each = f" = {(self.first + self.second) * 1024 / (2 * self.calls):.0f} KB each" if self.grows() else ""
        return f"{self.name:34} {self.calls:4} + {self.calls:<4} {self.first:+7.1f} / {self.second:+6.1f} MB{each}  ({self.seconds:.0f} s, process {self.private:.0f} MB, unnamed {self.unnamed:.1f} MB)"


class Rig:
    """The app with a big project in it, and one agent at work."""

    def __init__(self, tmp: Path, exe: Path) -> None:
        self.tmp = tmp
        # Without walls a sandbox needs no Linux machine. The model of the search by meaning is used
        # where its folder is named; without it the search goes by words.
        self.model = os.environ.get("DUCKY_SEARCH_MODEL_DIR", "")
        named = {"DUCKY_SEARCH_MODEL_DIR": self.model} if self.model else {}
        env = _isolated(tmp, exe, UEFN_DUCKY_SHARED_MCP_SLOT="93", DUCKY_PLUGIN_PYTHON=PYTHON, DUCKY_APP_DIR=str(_DUCKY_APP),
                        DUCKY_PLUGIN_HOST="rust", DUCKY_SANDBOX_WALLS="off", **named)
        self.server: Local | None = None
        self.web = Local(lambda _raw: {})  # every web request of the tools goes there, none out of this PC
        env["DUCKY_TESTS_WEB_ORIGIN"] = f"http://127.0.0.1:{self.web.port}"
        shape = big.Shape(minutes=1.0, steps=600, rounds=1, agents=1, chats=CHATS, history_mb=HISTORY_MB, plans=1, plan_steps=PLAN_STEPS)
        plan, where = big._lay_out(tmp, shape)
        plan["turns"]["stopped"] = [600, 60.0]
        stub = tmp / "stub.json"
        stub.write_text(json.dumps({"forget_s": big.FORGET_S, "trace": False, **{k: plan[k] for k in ("cli", "counts", "files", "turns")}}), encoding="utf-8")
        env["DUCKY_BIG_PROJECT"] = str(stub)
        self.project = Path(plan["project"])
        self._files()
        big._python(big._SEED.replace("cut(900)", "cut(2000)"), env, str(where))
        self.app = big.App(tmp, env, exe)
        try:
            self.app.request("POST", "/__rs/mcp/publish", {"origin": f"http://127.0.0.1:{self.app.port}"})
            self.state = json.loads((self.app.data / "rust_mcp.json").read_text(encoding="utf-8"))
            row = {"role": "assistant", "content": "working", "run_id": RUN, "requested_mode": "agent"}
            self.app.request("POST", "/__rs/store/chats/upsert_run_message",
                             {"conv_id": AGENT, "run_id": RUN, "message": row, "updated": time.time()})
            self.identity = {"conv_id": AGENT, "run_id": RUN, "project_root": str(self.project), "ducky_name": "Calls"}
            self.agent = Agent(self.state, self.identity)
        except BaseException:
            self.app.stop()
            raise

    def _files(self) -> None:
        line = "a line of a file an agent reads, needle {:06}\n"
        (self.project / "read.txt").write_text("".join(line.format(n) for n in range(4_400)), encoding="utf-8")
        (self.project / "edit.txt").write_text("".join(line.format(n) for n in range(4_400)), encoding="utf-8")
        diffed = self.project / "diff.txt"
        diffed.write_text("before\n" * 4, encoding="utf-8")
        for args in (["init", "-q"], ["add", "diff.txt"],
                     ["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "one"]):
            subprocess.run(["git", *args], cwd=self.project, check=True, creationflags=big.NO_WINDOW)
        diffed.write_text("".join(line.format(n) for n in range(44_000)), encoding="utf-8")

    def used(self, what: str = "used_mb") -> float:
        return self.app.call("memory_report", False, False, False, 1)["backend"]["heap"][what]

    def settled(self, over: float) -> float:
        """What is held now: at once when it is under ``over``, else the least of ten seconds."""
        time.sleep(1.0)
        least, until = self.used(), time.monotonic() + SETTLE_S
        while least >= over and time.monotonic() < until:
            time.sleep(1.0)
            least = min(least, self.used())
        return least

    def groups(self) -> dict[str, Group]:
        tool, call = self.agent.tool, self.app.call
        steps = [f"{PLANNED}-{n}" for n in range(PLAN_STEPS)]

        def edit(n: int) -> None:
            word = f"needle {n % 4_400:06}"
            tool("workspace_edit_file", path="edit.txt", old_text=word, new_text=f"changed {n:07}")
            tool("workspace_edit_file", path="edit.txt", old_text=f"changed {n:07}", new_text=word)

        def link(n: int, *, called: bool) -> None:
            agent = Agent(self.state, {**self.identity, "run_id": f"link-{n}"})
            agent.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})
            agent.ask("tools/list", {})
            if called:  # its answer is still on the way when it goes, as a killed agent's
                agent._send({"op": "mcp", "id": 99, "method": "tools/call",
                             "params": {"name": "workspace_read_file", "arguments": {"path": "read.txt"}}})
            agent.close()

        def events(_n: int) -> None:
            with socket.create_connection(("127.0.0.1", self.app.port), timeout=30) as sock:
                sock.sendall(b"GET /__panel_events?since=0 HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")

        def terminal(n: int, *, background: bool) -> None:
            sid = call("terminal_spawn", "powershell", str(self.project), f"t{n}", False, "", False, False, False)["session_id"]
            # In blocks: line by line 5 MB take a busy PC longer than the 30 s a window's call may.
            command = "$b = (('x' * 99) + \"`r`n\") * 520; 1..100 | ForEach-Object { $b }" if not background else "Start-Sleep 1"
            ran = call("terminal_request_command", sid, command, "agent", f"chat-{30 + n % 8:03}", True, not background, background, 5.0, 120.0, True)
            assert ran.get("ok"), ran
            call("terminal_kill", sid)

        def chat(_n: int) -> None:
            made = call("create_conversation", "")
            row = {"role": "assistant", "content": "x" * 100_000, "run_id": "r"}
            self.app.request("POST", "/__rs/store/chats/upsert_run_message",
                             {"conv_id": made["id"], "run_id": "r", "message": row, "updated": time.time()})
            call("load_messages", made["id"])
            call("delete_conversation", made["id"])

        def turn(n: int) -> None:
            chat_id = f"chat-{10 + n % 8:03}"
            call("send_message", chat_id, f"step {n}", "agent", "gpt-5.5")
            big._wait(lambda: chat_id not in call("list_running_agents"), 120, f"{chat_id}'s turn")

        def cut_turn(n: int) -> None:
            chat_id = f"chat-{20 + n % 8:03}"
            call("send_message", chat_id, f"stop me {n}", "agent", "gpt-5.5")
            time.sleep(0.5)
            call("cancel_agent", chat_id)
            big._wait(lambda: chat_id not in call("list_running_agents"), 120, "the stopped turn")

        def connected(n: int) -> None:
            self.connect()
            gone = n % 20 == 19  # seldom: Windows takes seconds to refuse a closed port
            if n % 3 == 0 and not gone:  # its tools asked for
                assert call("test_mcp_server", "standin").get("ok"), "the stand-in's tools were not listed"
            elif n % 3 == 1 and not gone:
                assert "text of a page" in tool("standin__read_page", a=str(n))
            elif not gone:  # a call whose agent goes away
                agent = Agent(self.state, {**self.identity, "run_id": f"cut-{n}"})
                agent._send({"op": "mcp", "id": 1, "method": "tools/call", "params": {"name": "standin__read_slowly", "arguments": {"a": str(n)}}})
                time.sleep(0.1)
                agent.close()
            else:  # the server gone, and back
                self.server.stop()
                self.agent.ask("tools/call", {"name": "standin__read_page", "arguments": {"a": str(n)}})
                self.server.start()
                assert "text of a page" in tool("standin__read_page", a=f"back {n}")

        def workflow(n: int) -> None:
            code = ("export const node = { kind: \"step\", inputs: [], outputs: [{ id: \"text\", type: \"text\", label: \"Text\" }], "
                    "settings: [], tools: [], builtins: [] };\n"
                    f"export default async function run(input, ducky) {{ return {{ text: \"run {n % 5} \" + \"x\".repeat(50000) }}; }}\n")
            nodes = [{"id": "s", "type": "start.manual", "x": 0, "y": 0}, {"id": "c", "type": "code.js", "x": 300, "y": 0, "config": {"code": code}},
                     {"id": "r", "type": "flow.output", "x": 600, "y": 0, "config": {"outputs": [{"name": "text", "value": "{{nodes.c.text}}"}]}}]
            edges = [{"source": "s", "target": "c", "kind": "main"}, {"source": "c", "target": "r", "kind": "main"}]
            tool("save_workflow", workflow_id="wf-calls", name="Calls", graph={"nodes": nodes, "edges": edges})
            ran = tool("run_workflow", workflow_id="wf-calls", wait=True)
            assert '"ok":true,"error":""' in ran and f"run {n % 5} xxx" in ran, ran[:500]
            tool("get_workflow", workflow_id="wf-calls")

        def sandbox(n: int) -> None:
            tool("sandbox_open")
            tool("sandbox_inventory", kind="all")
            tool("sandbox_events", since=0)
            tool("sandbox_stats", seconds=0)
            assert f"hi {n}" in tool("sandbox_run", command=f"cmd /c echo hi {n}", shell="powershell")
            tool("sandbox_clear")

        def meaning(n: int) -> None:
            asked = f"{words.choice(('make', 'find', 'repair', 'show'))} {words.choice(('a door', 'the sound', 'a picture', 'my plan'))} number {n}"
            tool("skill_search", query=asked)
            tool("ducky_get_tools", pattern=asked)

        def mail(n: int) -> None:
            """Four chats write 20 letters, read them, answer four, and are deleted."""
            chats = [call("create_conversation", "")["id"] for _ in range(4)]
            for i in range(24):
                to = chats[(i + 1 + i // 4 % 3) % 4]
                if i == 20:
                    for chat_id in chats:
                        assert "letter" in tool("ducky_agent_inbox", conv_id=chat_id)
                sent = tool("ducky_agent_send", to=to, sender=chats[i % 4], message=f"letter {n} {i} {words.randbytes(3_950).hex()}", expect_reply=False)
                assert "not_sent" not in sent, sent[:500]
            for chat_id in chats:
                call("delete_conversation", chat_id)

        words = random.Random(1)
        call("set_agent_allow_everything", AGENT, True)  # no Allow card: nobody is here to press it
        tool("sandbox_open")
        # Only a debug build runs a sandbox without walls; the optimized one refuses, as it should.
        walls = "cannot be switched off" in tool("sandbox_run", command="cmd /c echo hi", shell="powershell")
        if walls:
            print("a sandbox: not measured, this build has no sandbox without walls", flush=True)
        return {
            "read a file of 200 KB": Group(lambda _n: tool("workspace_read_file", path="read.txt", end_line=4_400), 150),
            "search": Group(lambda n: tool("workspace_search", pattern=f"needle {n:06}"), 100),
            "an answer put aside": Group(lambda _n: tool("workspace_search", pattern="needle", max_results=4_000), 25),
            "git diff of 2 MB": Group(lambda _n: tool("workspace_git", command="diff"), 15),
            "edit a file, and back": Group(edit, 12),
            "plan as outline": Group(lambda _n: tool("ducky_get_plan", chat_id=PLANNED, outline=True), 50),
            "change a plan step": Group(lambda n: tool("ducky_plan_update_node", chat_id=PLANNED, node_id=steps[n % PLAN_STEPS],
                                                       body_markdown=f"{n} " + "note " * 400), 12),
            "ducky_agent_list": Group(lambda _n: tool("ducky_agent_list", sender=AGENT), 100),
            "ducky_agent_transcript": Group(lambda _n: tool("ducky_agent_transcript", conv_id=AGENT), 2),
            "ducky_read_chat": Group(lambda _n: tool("ducky_read_chat", conv_id=AGENT), 3),
            "ducky_health": Group(lambda _n: tool("ducky_health"), 2),
            "ducky_memory_report": Group(lambda _n: tool("ducky_memory_report", collect=False), 15),
            "skill_search": Group(lambda n: tool("skill_search", query=f"place a device {n}"), 100),
            "skill_read_subskill": Group(lambda _n: tool("skill_read_subskill", pack_id="verse", subskill_id="core")),
            "an agent's connection": Group(lambda n: link(n, called=False), 40),
            "a connection cut in a call": Group(lambda n: link(n, called=True), 40),
            "a window's events, cut": Group(events),
            "a terminal with 5 MB": Group(lambda n: terminal(n, background=False), 12, 4),
            "a background command": Group(lambda n: terminal(n, background=True), 12, 4),
            "a chat made and deleted": Group(chat, 40),
            "a turn of an agent": Group(turn, 24, 8),
            "a turn stopped half-way": Group(cut_turn, 4),
            "chat list": Group(lambda _n: call("list_all_conversations")),
            "a chat's page": Group(lambda _n: call("load_messages", AGENT, None, 300), 3),
            "plan in the window": Group(lambda _n: call("get_plan", PLANNED), 15),
            "running agents": Group(lambda _n: call("list_running_agents")),
            "health page": Group(lambda _n: call("ducky_health_snapshot"), 2),
            "a connected server": Group(connected, 100),
            "a workflow saved and run": Group(workflow, 30),
            **({} if walls else {"a sandbox": Group(sandbox, 12)}),
            "search by meaning" if self.model else "search by words, no model here": Group(meaning, 40),
            "team mail, 24 letters": Group(mail, 20),
        }

    def measure(self, name: str, group: Group, times: int) -> Row:
        count, began, n = group.calls * times, time.monotonic(), 0

        def run(many: int) -> None:
            nonlocal n
            todo, n = range(n, n + many), n + many
            if group.side_by_side == 1:
                for i in todo:
                    group.work(i)
                return

            def share(first: int) -> None:
                try:
                    for i in todo[first::group.side_by_side]:
                        group.work(i)
                finally:
                    self._hang_up()  # this thread's connection ends with it

            with ThreadPoolExecutor(group.side_by_side) as pool:
                for _ in pool.map(share, range(group.side_by_side)):
                    pass

        run(max(1, min(WARM, count // 2)))
        start = self.settled(float("inf"))
        run(count)
        half = self.settled(start + KEEPS_MB)
        run(count)
        end = self.settled(half + KEEPS_MB)
        return Row(name, count, half - start, end - half, time.monotonic() - began, big._private(self.app.proc.pid), self.used("unnamed_mb"))

    def _hang_up(self) -> None:
        conn = getattr(self.app._local, "conn", None)
        if conn is not None:
            conn.close()
            self.app._local.conn = None

    def connect(self) -> None:
        """The stand-in for a connected site, added and switched on once."""
        if self.server is None:
            self.server = Local(connected_server)
            url = f"http://127.0.0.1:{self.server.port}/mcp"
            self.app.call("create_mcp_server", "standin", "Stand-in", "", "", [], {}, "standin", [], "http", url, {})
            self.app.call("set_mcp_server_enabled", "standin", True)

    def waiting_calls(self, many: int = 6) -> tuple[float, float]:
        """What each of ``many`` calls takes at its start, and holds while its tool is still at work.
        Their runs have no saved reply yet, as an agent's first calls."""
        self.connect()
        self.agent.tool("standin__read_page", a="first")
        before, agents = self.used("unnamed_mb"), []
        for n in range(many):
            agents.append(Agent(self.state, {**self.identity, "run_id": f"wait-{n}"}))
            agents[-1]._send({"op": "mcp", "id": 1, "method": "tools/call", "params": {"name": "standin__read_slowly", "arguments": {"a": "wait"}}})
        held = []
        for _ in range(24):
            time.sleep(0.5)
            held.append(self.used("unnamed_mb"))
        for agent in agents:
            agent.sock.settimeout(60)
            assert "text of a page" in json.dumps(agent._read()), "a waiting call got no answer"
            agent.close()
        return (max(held) - before) / many, (min(held) - before) / many

    def waiting_pages(self, many: int, first: int) -> float:
        """The most ``many`` web_fetch calls of the big chat take together, until their slow pages came."""
        links = [f"https://slow-{first + n}.example/page" for n in range(many)]
        self.app.call("set_agent_allow_everything", AGENT, True)  # no Allow card: nobody is here to press it
        typed = {"role": "user", "content": "read " + " and ".join(links)}
        self.app.request("POST", "/__rs/store/chats/upsert_run_message", {"conv_id": AGENT, "run_id": "", "message": typed, "updated": time.time()})
        before = self.used("unnamed_mb")
        agents = [Agent(self.state, self.identity) for _ in links]
        for agent, link in zip(agents, links, strict=True):
            agent._send({"op": "mcp", "id": 1, "method": "tools/call", "params": {"name": "web_fetch", "arguments": {"url": link}}})
        held, until = [], time.monotonic() + PAGE_S
        while time.monotonic() < until:
            time.sleep(0.3)
            held.append(self.used("unnamed_mb"))
        for agent in agents:
            answer = json.dumps(agent._read())
            assert "the text of a slow page" in answer, answer[:600]
            agent.close()
        return max(held) - before

    def own_ai(self) -> float:
        """The same for a turn of Ducky's own AI: a stand-in model that takes its time."""
        done = threading.Event()
        model = Local(lambda _raw: done.wait(170) and {"kind": "done"})
        self.app.request("POST", "/__rs/panel_chats/fake_provider", {"url": f"http://127.0.0.1:{model.port}/"})
        try:
            return self.running_turn()
        finally:
            done.set()
            self.app.request("POST", "/__rs/panel_chats/fake_provider", {"url": ""})
            model.stop()

    def running_turn(self) -> float:
        """What a turn in the 50 MB chat holds while its agent works, over what was held before."""
        before = self.used("unnamed_mb")
        self.app.call("send_message", AGENT, "work for a while", "agent", "gpt-5.5")
        held = []
        for _ in range(8):  # its start reads the chat: what stays after that is the least seen
            time.sleep(3.0)
            held.append(self.used("unnamed_mb"))
        assert AGENT in self.app.call("list_running_agents"), "the turn ended before it was measured"
        self.app.call("cancel_agent", AGENT)
        big._wait(lambda: not self.app.call("list_running_agents"), 120, "the measured turn")
        return min(held) - before

    def stop(self) -> None:
        if self.server is not None:
            self.server.stop()
        self.web.stop()
        self.agent.close()
        self._hang_up()
        self.app.stop()


def run_all(tmp: Path, exe: Path, times: int, only: list[str]) -> tuple[list[Row], float, tuple[float, float], float]:
    rig, rows, turn, waiting, page = Rig(tmp, exe), [], 0.0, (0.0, 0.0), 0.0
    try:
        print(f"\nat the start: {rig.used():.1f} MB used", flush=True)
        if not only or "a running turn" in only:
            turn = rig.running_turn()
            print(f"a turn at work in the {HISTORY_MB} MB chat holds {turn:.1f} MB", flush=True)
            # Measured, not judged: it still keeps the chat to shorten it once when it was too long.
            print(f"a turn of Ducky's own AI in it holds {rig.own_ai():.1f} MB", flush=True)
        if not only or "calls that wait" in only:
            waiting = rig.waiting_calls()
            print(f"a call takes {waiting[0]:.1f} MB at its start and holds {waiting[1]:.1f} MB while its tool works", flush=True)
        if not only or "pages that wait" in only:
            one, page = rig.waiting_pages(1, 0), rig.waiting_pages(PAGES, 1) / PAGES
            print(f"a web_fetch takes {one:.1f} MB until its page came, {PAGES} at once {page * PAGES:.1f} MB", flush=True)
            page = max(one, page)
        for name, group in rig.groups().items():
            if only and name not in only:
                continue
            try:
                rows.append(rig.measure(name, group, times))
            except Exception as exc:
                print(f"{name}: failed, {exc}", flush=True)  # a job cut off later still names it
                raise AssertionError(f"{name}: {exc}\n{_tail(rig.app.log)}") from exc
            print(rows[-1].line(), flush=True)
        report = rig.app.call("memory_report", False, False, False, 1)["backend"]
        print(f"at the end: {report['heap']}, {report['stores']}", flush=True)
    finally:
        rig.stop()
    return rows, turn, waiting, page


@pytest.mark.timeout(1800)
def test_no_kind_of_call_leaves_anything_behind(tmp_path: Path) -> None:
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built")
    rows, turn, waiting, page = run_all(tmp_path, exe, 1, [])
    assert turn < TURN_HOLDS_MB, f"a running turn holds {turn:.0f} MB of its chat"
    assert waiting[0] < CALL_STARTS_MB, f"a call takes {waiting[0]:.0f} MB at its start"
    assert waiting[1] < CALL_HOLDS_MB, f"a call holds {waiting[1]:.1f} MB while its tool works"
    assert page < PAGE_TAKES_MB, f"a web_fetch takes {page:.0f} MB until its page came"
    grown = [row.line() for row in rows if row.grows()]
    assert not grown, "these keep memory for each call:\n" + "\n".join(grown)


def test_only_growth_in_the_second_half_counts() -> None:
    assert not Row("a cache that fills", 300, 14.0, 0.2, 1).grows()
    leak = Row("ended terminals", 300, 310.0, 305.0, 1)
    assert leak.grows() and "1050 KB each" in leak.line()


def main() -> int:
    ask = argparse.ArgumentParser(description="Call every kind of thing and print what the backend keeps.")
    ask.add_argument("--times", type=int, default=1, help="as many times the calls of the test")
    ask.add_argument("groups", nargs="*")
    said, exe = ask.parse_args(), backend_exe()
    if exe is None:
        raise SystemExit("DUCKY_BACKEND_EXE names no backend, and none is built here")
    with tempfile.TemporaryDirectory(prefix="ducky-calls-", ignore_cleanup_errors=True) as tmp:
        rows, turn, waiting, page = run_all(Path(tmp), exe, said.times, said.groups)
    return int(page >= PAGE_TAKES_MB or turn >= TURN_HOLDS_MB or waiting[0] >= CALL_STARTS_MB or waiting[1] >= CALL_HOLDS_MB or any(row.grows() for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
