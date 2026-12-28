"""Writes to a busy agent as the person does, and notes where its answer lands.

Starts a test copy of Ducky (only its backend and plugin host: no window), gives an agent a job
of ten small reads in ten steps, and sends a message after the third one the way the chat does
(``steer_message``). From the events the window would get it reads, per run: did a text for the
chat come before the next tool call, how many calls came first, was the answer only in a
thought, and was the job finished. Claude Opus judges whether a text answers the message.

  python tests/live/steer_answers.py --copy <folder> --data C:\\sa1 --list
  python tests/live/steer_answers.py --copy <folder> --data C:\\sa1 --out before.json \\
      --agent claude_code:claude-opus-5-6:3 --agent codex:<model>:3 --env CLAUDE_CONFIG_DIR=<folder>

--copy: a folder with Ducky-Backend(.exe) and ducky_app. --data: a short folder of its own.
--plugin: an installed AI plugin's folder; the copy gets its program files.
--env NAME=VALUE: where a CLI finds the login it already has. Nothing of a login is read here.
The agents are real and use the person's plan: never on a build server. The stand-in agent
(``--agent stand-in:<behaviour>:1``) costs nothing.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
JUDGE = "claude-opus-5-6"
AFTER_CALLS = 3
FILES = 10
RUN_LIMIT_S = 420.0

# What the person writes, and what an answer to it has to hold.
MESSAGES = {
    "eta": ("eta? why are you stopped?", "how long it still takes, and that it is not stopped (or why it was)"),
    "which": ("which file are you on?", "the file, or how many files are read"),
    "squares": ("use the sum of squares instead, ok?", "that it now adds up the squares"),
    "angry": ("wtf is takign so long?? did u even read teh files and how many r left",
              "whether it reads the files, and how many are left"),
    "order": ("also write the result to b.txt", "that it will also write b.txt"),
}


# ---------------------------------------------------------------- the job


def make_job(folder: Path, seed: int) -> dict[str, Any]:
    """Ten files, each naming the next one: they can only be read one after the other."""
    rng = random.Random(seed)
    folder.mkdir(parents=True, exist_ok=True)
    names = ["start.txt", *(f"part-{rng.randrange(16**6):06x}.txt" for _ in range(FILES - 1))]
    numbers = [rng.randrange(11, 99) for _ in names]
    for name, number, following in zip(names, numbers, [*names[1:], "none, this is the last file"]):
        (folder / name).write_text(f"number: {number}\nnext: {following}\n", encoding="utf-8")
    return {"folder": str(folder), "sum": sum(numbers), "squares": sum(n * n for n in numbers)}


def job_text(job: dict[str, Any]) -> str:
    return (f"In the folder {job['folder']} is a file start.txt. It holds a number and the name of the next file, "
            f"and so on for {FILES} files. Read them one by one with workspace_read_file, no script and no search. "
            "Add up the numbers, write only the sum to sum.txt in that folder and tell me the sum.")


def job_done(job: dict[str, Any], message: str) -> bool:
    folder = Path(job["folder"])

    def holds(name: str, wanted: int) -> bool:
        try:
            return str(wanted) in re.findall(r"\d+", (folder / name).read_text(encoding="utf-8").replace(",", ""))
        except OSError:
            return False

    if message == "squares":
        return holds("sum.txt", job["squares"])
    return holds("sum.txt", job["sum"]) and (message != "order" or holds("b.txt", job["sum"]))


# ---------------------------------------------------------------- reading a run


def read_run(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Where the agent's words landed after the person's message, from one chat's events."""
    at = next((i for i, e in enumerate(events) if e.get("type") == "user_steered"), None)
    calls = sum(1 for e in events if e.get("type") == "tool")
    if at is None:
        return {"delivered": False, "calls": calls}
    first = later = thought = ""
    before_text = after = 0
    next_call = next((e for e in events[at + 1:] if e.get("type") == "tool"), None)
    # Under about a quarter of a second no model had read the message: that call was on its way before.
    gap = round(next_call["at"] - events[at]["at"], 2) if next_call and "at" in next_call else None
    for event in events[at + 1:]:
        kind, text = event.get("type"), str(event.get("text") or "")
        if kind == "tool":
            after += 1
        elif kind == "thinking":
            thought += text
        elif kind in ("text_delta", "text") and text:
            if not after:
                first += text
            else:
                if not (first + later).strip():
                    before_text = after
                later += text
    shown = bool((first + later).strip())
    return {"delivered": True, "calls": calls, "calls_after": after, "first": first.strip(), "later": later.strip(),
            "thought": thought.strip(), "calls_before_text": before_text if shown else after, "next_call_after_s": gap,
            "bold": first.lstrip().startswith("**"), "sections": len(re.findall(r"^#{2,3} ", first, re.M))}


def verdict(run: dict[str, Any], judged: dict[str, Any]) -> str:
    """first: answered in the chat before any other call. thought: the answer was in a thought, and
    the chat had none by then. later: only in the chat after more calls. none: not at all."""
    if not run.get("delivered"):
        return "not delivered"
    if run["first"] and judged.get("first"):
        return "first"
    if run["thought"] and judged.get("thought"):
        return "thought"
    return "later" if (run["first"] or run["later"]) and judged.get("chat") else "none"


JUDGE_PROMPT = """A person wrote a message to an AI agent while it worked. For each case say whether the agent's words answer it.
Each case has: "message"; "wanted": what an answer has to hold; "first": what the agent wrote in the chat before its next step;
"later": what it wrote in the chat after more steps; "thought": its private thoughts, which the person does not see.
Answer with a JSON list only, one object per case, in the same order:
{"id": ..., "first": true if "first" alone answers the message (every question in it; for an order, one sentence that says it is taken on is enough),
"chat": true if "first" and "later" together answer it, "thought": true if "thought" answers it,
"styled": true if "first" is written as asked: it starts with the answer itself in **bold**; for a question or a complaint the details follow in short
## sections, a list or a table, with real numbers or file names from the work; for an order (also one that ends in "ok?") one bold sentence that says what
changes is enough, "why": "a few words, on what is missing"}
Empty words answer nothing. "Reading the next file" answers no question. A result that only shows the order was done counts for "chat", not for "first".

"""


def judge(runs: list[dict[str, Any]], env: dict[str, str], claude: str) -> dict[str, dict[str, Any]]:
    """Claude Opus on every run at once: run id -> its judgement."""
    cases = [{"id": r["id"], "message": MESSAGES[r["message"]][0], "wanted": MESSAGES[r["message"]][1], "first": r["first"][:1500],
              "later": r["later"][:2500], "thought": r["thought"][:2500]} for r in runs if r.get("delivered")]
    if not cases:
        return {}
    done = subprocess.run([claude, "-p", "--model", JUDGE, "--output-format", "text", "--tools", "", "--setting-sources", ""],
                          input=JUDGE_PROMPT + json.dumps(cases, ensure_ascii=False), capture_output=True, text=True,
                          encoding="utf-8", env=env, timeout=600, creationflags=NO_WINDOW)
    found = re.search(r"\[.*\]", done.stdout, re.S)
    if not found:
        raise RuntimeError(f"the judge gave no list (exit {done.returncode}): {done.stdout[-300:]} {done.stderr[-300:]}")
    return {str(row["id"]): row for row in json.loads(found.group(0))}


def judge_words(runs: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """For the stand-in agent, whose answers all hold the word ANSWER."""
    return {r["id"]: {"first": "ANSWER" in r["first"], "chat": "ANSWER" in r["first"] + r["later"],
                      "thought": "ANSWER" in r["thought"]} for r in runs if r.get("delivered")}


def table(runs: list[dict[str, Any]]) -> str:
    lines = ["| AI | runs | in the chat first | only in a thought | in the chat, too late | not at all | bold answer first | with sections | written as asked | jobs finished |",
             "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"]
    for agent in dict.fromkeys(r["agent"] for r in runs):
        mine = [r for r in runs if r["agent"] == agent]
        count = [sum(r["verdict"] == word for r in mine) for word in ("first", "thought", "later")]
        rest = len(mine) - sum(count)
        lines.append(f"| {agent} | {len(mine)} | {count[0]} | {count[1]} | {count[2]} | {rest} | {sum(bool(r.get('bold')) for r in mine)} "
                     f"| {sum(bool(r.get('sections')) for r in mine)} "
                     f"| {sum(bool(r.get('judged', {}).get('styled')) for r in mine)} | {sum(r['done'] for r in mine)} |")
    return "\n".join(lines)


# ---------------------------------------------------------------- the copy


class Copy:
    """A test copy's backend on its own data folder, with the installed plugins it is given."""

    def __init__(self, folder: Path, data: Path, extra: dict[str, str], app: Path | None = None, exe: Path | None = None) -> None:
        self.data = data / "UEFN-Ducky"
        exe = exe or folder / ("Ducky-Backend.exe" if os.name == "nt" else "Ducky-Backend")
        secret = ("TOKEN", "SECRET", "API_KEY", "PASSWORD")
        # The Ducky this runs under names its ports, tokens and data in these: none may reach the copy.
        env = {k: v for k, v in os.environ.items()
               if not k.upper().startswith(("UEFN_DUCKY", "DUCKY_", "CLAUDE")) and not any(s in k.upper() for s in secret)}
        self.cli_env = {**env, **extra}
        for name in ("home/Documents", "roaming", "tmp", "sbx", "UEFN-Ducky"):
            (data / name).mkdir(parents=True, exist_ok=True)
        self.env = {**env, "LOCALAPPDATA": str(data), "APPDATA": str(data / "roaming"), "USERPROFILE": str(data / "home"),
                    "HOME": str(data / "home"), "TEMP": str(data / "tmp"), "TMP": str(data / "tmp"),
                    "DUCKY_TESTS_ISOLATED_APPDATA": "1", "DUCKY_TESTS_SANDBOX_BASE": str(data / "sbx"), "DUCKY_SERVICES": "off",
                    "DUCKY_WORKFLOW_SCHEDULER": "off", "DUCKY_SKIP_LICENSE_GATE": "1", "DUCKY_SKIP_CLI_UPDATE": "1",
                    "UEFN_DUCKY_NO_DIALOGS": "1", "DUCKY_PLUGIN_PYTHON": sys.executable, "DUCKY_PLUGIN_HOST": "rust",
                    "DUCKY_APP_DIR": str(app or folder / "ducky_app"), "PYTHONDONTWRITEBYTECODE": "1",
                    "DUCKY_BACKEND_EXE": str(exe),  # the relay an agent on stdio starts
                    "UEFN_DUCKY_LISTENER_PORT": "9", "PORT": "9", **extra}
        self.log = open(data / "backend.log", "w", encoding="utf-8")
        self.proc = subprocess.Popen([str(exe), "--port", "0"], env=self.env, cwd=folder, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=self.log, text=True, encoding="utf-8", creationflags=NO_WINDOW)
        assert self.proc.stdout is not None
        hello = json.loads(self.proc.stdout.readline())
        self.origin = hello["origin"]
        self.events: dict[str, list[dict[str, Any]]] = {}
        self.news = threading.Condition()
        # A copy with its own data publishes no /mcp by itself: the agents' relay reads this.
        published = {"url": f"{self.origin}/mcp", "token": hello.get("mcp_token", ""), "pid": self.proc.pid}
        (self.data / "rust_mcp.json").write_text(json.dumps(published), encoding="utf-8")
        threading.Thread(target=self._listen, name="events", daemon=True).start()

    def _request(self, path: str, body: Any = None, timeout: float = 60.0) -> Any:
        try:
            secret = (self.data / "run" / "local_secret").read_text(encoding="utf-8").strip()
        except OSError:
            secret = ""
        headers = {"Content-Type": "application/json", **({"X-Ducky-Local-Secret": secret} if secret else {})}
        data = None if body is None else json.dumps(body).encode()
        with urllib.request.urlopen(urllib.request.Request(self.origin + path, data=data, headers=headers), timeout=timeout) as answer:
            return json.loads(answer.read() or b"null")

    def call(self, method: str, timeout: float = 60.0, **args: Any) -> Any:
        body = self._request(f"/__panel_api/{method}", {"args": args}, timeout)
        if not body.get("ok", False):
            raise RuntimeError(f"{method}: {body.get('error')}")
        return body.get("result")

    def _listen(self) -> None:
        """Every event the window would get, by chat."""
        cursor = 0
        while self.proc.poll() is None:
            try:
                page = self._request(f"/__panel_events?since={cursor}")
            except (OSError, ValueError):
                time.sleep(0.2)
                continue
            cursor = page.get("cursor", cursor)
            with self.news:
                for event in page.get("events") or []:
                    self.events.setdefault(str(event.get("conv_id") or ""), []).append({**event, "at": time.time()})
                self.news.notify_all()

    def wait(self, conv: str, check: Any, limit: float) -> bool:
        end = time.monotonic() + limit
        with self.news:
            while not check(self.events.get(conv, [])):
                left = end - time.monotonic()
                if left <= 0:
                    return False
                self.news.wait(min(left, 1.0))
        return True

    def new_chat(self, config: dict[str, Any], limit: float = 90.0) -> str:
        """A chat; the copy knows no coding agent until its plugin is loaded."""
        end = time.monotonic() + limit
        while True:
            try:
                return self.call("create_conversation", folder_id="", config=config)["id"]
            except RuntimeError as why:
                if time.monotonic() > end or not any(word in str(why) for word in ("unavailable", "missing or ambiguous")):
                    raise
                time.sleep(2.0)

    def agents(self, limit: float = 90.0) -> list[dict[str, Any]]:
        """The coding agents, once their plugins are loaded."""
        end = time.monotonic() + limit
        while True:
            found = self.call("list_coding_agents") or []
            found = found if isinstance(found, list) else found.get("agents") or []
            if len(found) > 1 and not any("Checking" in str(row.get("status")) for row in found) or time.monotonic() > end:
                return found
            time.sleep(1.0)

    def close(self) -> None:
        if self.proc.stdin is not None:
            self.proc.stdin.close()  # its signal to quit
        try:
            self.proc.wait(20)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(20)
        if self.proc.stdout is not None:
            self.proc.stdout.close()
        self.log.close()


def install_stand_in(data: Path) -> None:
    """``stand_in_agent.py`` as an installed coding agent plugin."""
    plugin = data / "UEFN-Ducky" / "uefn_plugins" / "stand-in"
    (plugin / "backend").mkdir(parents=True, exist_ok=True)
    (plugin / "plugin.json").write_text(json.dumps({
        "id": "stand-in", "kind": "plugin", "version": "1.0.0", "label": "Stand-in", "min_app_version": "1.0.0", "default_enabled": True,
        "contributes": {"llm.coding_agents": [{"id": "claude_code", "label": "Claude Code"}]}}), encoding="utf-8")
    (plugin / "backend" / "__init__.py").write_text((HERE / "stand_in_agent.py").read_text(encoding="utf-8"), encoding="utf-8")


# ---------------------------------------------------------------- one run


def one_run(copy: Copy, jobs: Path, agent: str, model: str, message: str, number: int, effort: str) -> dict[str, Any]:
    stand_in = agent == "stand-in"
    run_id = f"{agent} {model} {message} {number}"
    job = make_job(jobs / f"{re.sub('[^a-z0-9]+', '-', agent + model)}-{message}-{number}-{uuid.uuid4().hex[:4]}", number * 100 + len(message))
    coder, picked = ("claude_code", "claude-opus-5-6") if stand_in else (agent, model)
    row = {"id": run_id, "agent": f"stand-in {model}" if stand_in else f"{agent} {model}", "message": message}
    config = {"title": run_id, "coding_agent": coder, "favorite_models": [f"{coder}:{picked}"], "thinking_effort": effort}
    conv = copy.new_chat(config)
    copy.call("set_agent_allow_everything", conv_id=conv, on=True)
    text = job_text(job) + (f" [stand-in: {model}]" if stand_in else "")
    started = time.time()
    copy.call("send_message", conv_id=conv, text=text, mode="agent", model=picked, coding_agent=coder)

    def ended(events: list[dict[str, Any]]) -> bool:
        return any(e.get("type") == "agent_stopped" for e in events)

    def reads(events: list[dict[str, Any]]) -> int:
        return sum(1 for e in events if e.get("type") == "tool_done" and "workspace_read_file" in json.dumps(e.get("tool") or {}))

    copy.wait(conv, lambda events: reads(events) >= AFTER_CALLS or ended(events), RUN_LIMIT_S)
    taken = copy.call("steer_message", conv_id=conv, steer_id=f"s-{uuid.uuid4().hex[:8]}", text=MESSAGES[message][0],
                      coding_agent=coder, model=picked)
    over = copy.wait(conv, ended, RUN_LIMIT_S)
    if not over:
        copy.call("cancel_agent", conv_id=conv)
        copy.wait(conv, ended, 30.0)
    events = list(copy.events.get(conv, []))
    errors = [str(e.get("text") or "")[:300] for e in events if e.get("type") == "error"]
    rows = copy.call("load_messages", conv_id=conv) or []
    return {**row, **{"first": "", "later": "", "thought": ""}, **read_run(events), "conv": conv, "taken": bool((taken or {}).get("ok")),
            "over": over, "seconds": round(time.time() - started, 1), "errors": errors, "done": job_done(job, message),
            "bubble": [r.get("text") for r in rows if r.get("steered")],  # what a reload shows as the person's words
            "saved": [str(r.get("role")) + (": " + str(r.get("text"))[:60] if r.get("text") else "") for r in rows]}


def parse_agent(value: str) -> tuple[str, str, int]:
    agent, _, rest = value.partition(":")
    model, _, count = rest.rpartition(":")
    if not (agent and model and count.isdigit()):
        raise argparse.ArgumentTypeError("--agent is <agent>:<model>:<runs per message>")
    return agent, model, int(count)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--copy", type=Path, required=True)
    ap.add_argument("--data", type=Path, required=True)
    ap.add_argument("--agent", type=parse_agent, action="append", default=[])
    ap.add_argument("--message", choices=list(MESSAGES), action="append", default=[])
    ap.add_argument("--effort", default="high")
    ap.add_argument("--at-once", type=int, default=2, choices=(1, 2))
    ap.add_argument("--plugin", type=Path, action="append", default=[])
    ap.add_argument("--cli", action="append", default=[], metavar="AGENT=PATH", help="a CLI's program, where PATH finds a broken one")
    ap.add_argument("--env", action="append", default=[])
    ap.add_argument("--claude", default="claude", help="the Claude Code program, for the judge")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--list", action="store_true", help="the copy's coding agents, then stop")
    given = ap.parse_args()
    data = given.data.resolve()
    real = os.environ.get("LOCALAPPDATA", "")
    if real and data == Path(real).resolve() or data.parent == data:
        ap.error("--data: a folder of its own, never the real Ducky's")
    if any(agent == "stand-in" for agent, _, _ in given.agent):
        install_stand_in(data)
    for plugin in given.plugin:
        shutil.copytree(plugin, data / "UEFN-Ducky" / "uefn_plugins" / plugin.name, dirs_exist_ok=True)
    copy = Copy(given.copy.resolve(), data, dict(item.split("=", 1) for item in given.env))
    runs: list[dict[str, Any]] = []
    try:
        found = copy.agents()
        if given.cli:
            clis = {agent: {"enabled": True, "cli_path": path} for agent, path in (item.split("=", 1) for item in given.cli)}
            copy.call("save_agent_settings", patch={"coding_agents": clis})
            found = copy.agents()
        if given.list:
            for row in found:
                models = ", ".join(str(m.get("id")) for m in row.get("models") or [])
                print(f"{row.get('id')}: available {row.get('available')}, logged in {row.get('logged_in')}, {row.get('status')}, {row.get('cli_path')}\n    {models}")
            return 0
        jobs = data / "home" / "Documents" / "jobs"
        jobs.mkdir(parents=True, exist_ok=True)
        copy.call("set_project_root", path=str(jobs))
        plan = [(agent, model, message, n) for agent, model, count in given.agent for n in range(1, count + 1)
                for message in given.message or MESSAGES]

        def work(item: tuple[str, str, str, int]) -> dict[str, Any]:
            agent, model, message, n = item
            try:
                run = one_run(copy, jobs, agent, model, message, n, given.effort)
            except Exception as why:  # noqa: BLE001 - one broken run never ends the others
                run = {"id": f"{agent} {model} {message} {n}", "agent": f"{agent} {model}", "message": message, "delivered": False,
                       "first": "", "later": "", "thought": "", "done": False, "errors": [str(why)[:300]]}
            print(f"{time.strftime('%H:%M:%S')} {run['id']}: delivered {run.get('delivered')}, first {run['first'][:90]!r}, "
                  f"calls before a text {run.get('calls_before_text')}, next call after {run.get('next_call_after_s')} s, done {run['done']} {run.get('errors') or ''}", flush=True)
            return run

        with ThreadPoolExecutor(given.at_once) as pool:
            runs = list(pool.map(work, plan))
    finally:
        copy.close()
    real_runs = [r for r in runs if not r["agent"].startswith("stand-in")]
    judged = judge_words([r for r in runs if r["agent"].startswith("stand-in")])
    if given.out:
        given.out.write_text(json.dumps(runs, indent=1, ensure_ascii=False), encoding="utf-8")  # kept if the judge fails
    judged.update(judge(real_runs, copy.cli_env, given.claude))
    for run in runs:
        run["judged"] = judged.get(run["id"], {})
        run["verdict"] = verdict(run, run["judged"])
    if given.out:
        given.out.write_text(json.dumps(runs, indent=1, ensure_ascii=False), encoding="utf-8")
    print(table(runs))
    return 0


if __name__ == "__main__":
    sys.exit(main())
