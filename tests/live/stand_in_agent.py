"""A coding agent plugin that does ``steer_answers.py``'s job with real tool calls and no model.

How it takes the person's message is in its job's text, ``[stand-in: <behaviour>]``:
  answers   answers in the chat, then goes on
  thinks    answers in a thought only
  silent    goes on without a word
  follows   goes on without a word until Ducky's own message after it says to reply first
  note      takes no message while it works (as Codex): it reads it in a tool result, and answers
  reminded  as note, but goes on without a word until a tool result says the person still waits
"""

import json
import os
import queue
import re
import time
import urllib.request
from pathlib import Path

from backend.agent.coding_agents.base import CodingAgentCapabilities, CodingAgentInfo, CodingAgentLaunchResult

WROTE = {}  # chat -> the messages it was handed
READ = "mcp__uefn__workspace_read_file"


class Tools:
    """The chat's own session on the app's /mcp."""

    def __init__(self, conv_id):
        app = json.loads(Path(os.environ["LOCALAPPDATA"], "UEFN-Ducky", "rust_mcp.json").read_text(encoding="utf-8"))
        self.url = app["url"]
        self.headers = {"Content-Type": "application/json", "X-Ducky-Mcp-Token": app["token"], "X-Ducky-Identity": json.dumps({"conv_id": conv_id})}
        self.post("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "stand-in", "version": "1"}})

    def post(self, method, params):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        with urllib.request.urlopen(urllib.request.Request(self.url, data=body, headers=self.headers), timeout=60) as answer:
            session = answer.headers.get("Mcp-Session-Id")
            if session:
                self.headers["Mcp-Session-Id"] = session
            return json.loads(answer.read() or b"{}").get("result") or {}

    def read(self, path):
        blocks = self.post("tools/call", {"name": "workspace_read_file", "arguments": {"path": path}}).get("content") or []
        return "\n".join(str(b.get("text") or "") for b in blocks)


class Adapter:
    id, label = "claude_code", "Claude Code"
    capabilities = CodingAgentCapabilities()

    def detect(self, *_a, **_kw):
        return CodingAgentInfo(self.id, self.label, enabled=True, available=True, status="ok", models=[{"id": "claude-opus-5-6"}])

    def send_user_message(self, conv_id, steer_id, text):
        inbox = WROTE.get(conv_id)
        if inbox is None:
            return False
        inbox.put((steer_id, text))
        return True

    def launch(self, *, prompt, push, conv_id="", **_kw):
        behaviour = re.findall(r"\[stand-in: (\w+)\]", prompt)[-1]
        folder = Path(re.findall(r"In the folder (.+?) is a file start\.txt", prompt)[-1])
        tools, blocks, total, reads = Tools(conv_id), [], 0, 0
        if behaviour not in ("note", "reminded"):
            WROTE[conv_id] = queue.Queue()

        def say(kind, text):
            push({"type": "thinking" if kind == "thinking" else "text_delta", "text": text})
            blocks.append({"type": kind, "text": text})

        name = "start.txt"
        while name.endswith(".txt"):
            time.sleep(0.2)
            call = {"id": f"c{reads}", "name": READ, "arguments": {"path": str(folder / name)}}
            push({"type": "tool", "tool": {**call, "status": "pending"}})
            text = tools.read(str(folder / name))
            push({"type": "tool_done", "success": True, "tool": {**call, "status": "success", "result": text}})
            blocks.append({"type": "tool_call", **call, "status": "success", "result": {"ok": True, "data": text, "hint": ""}})
            reads += 1
            total += int(re.search(r"number: (\d+)", text).group(1))
            name = re.search(r"next: (\S+)", text).group(1)
            answer = f"ANSWER: {reads} files are read."
            if conv_id not in WROTE:
                if ("The person" if behaviour == "note" else "still waiting") in text:
                    say("text", answer)
                continue
            for _ in range(WROTE[conv_id].qsize()):  # what comes in while it reads these is for its next step
                steer_id, words = WROTE[conv_id].get()
                blocks.append({"type": "user", "text": words, "after": call["id"]})
                push({"type": "user_steered", "steer_id": steer_id, "text": words})
                if steer_id and behaviour == "answers":  # a reply of its own, then what Ducky says after it
                    say("text", answer)
                    _, words = WROTE[conv_id].get(timeout=20)
                    blocks.append({"type": "user", "text": words, "after": call["id"]})
                    push({"type": "user_steered", "steer_id": "", "text": words})
                    say("text", "Going on.")
                elif steer_id and behaviour == "thinks":
                    say("thinking", answer)
                elif not steer_id and behaviour == "follows":
                    say("text", answer)
        WROTE.pop(conv_id, None)
        (folder / "sum.txt").write_text(str(total), encoding="utf-8")
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text=f"The sum is {total}.", blocks=blocks)


def register(api):
    api.register_coding_agent("claude_code", Adapter)
