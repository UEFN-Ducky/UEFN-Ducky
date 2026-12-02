"""Python app (from source) against the Rust backend (a build's ``Ducky-Backend``), headless.

    py -3 scripts/bench_compare.py --rust dist/<app>/Ducky-Backend.exe [--runs 3] [--idle 60] [--load 60]

Each run starts both from a fresh temp data folder holding the same seeded ``ducky.db``, then:
cold start to hello; working set, private bytes and CPU % after ``--idle`` seconds; the tool
server's start to its first ``tools/list``; 8 agents calling 10 tools a second each for
``--load`` seconds (peak memory, CPU, and ``get_settings`` / ``list_plans`` latency meanwhile),
then flat out for 10 s (tool calls a second it takes); and 200 panel calls a click makes. Prints a Markdown table of medians: Python / Rust / ratio.

Fake data and temp folders only: no account, no provider, no window. Calls use http.client
(urllib's proxy lookup adds ~14 ms a call on Windows). The Python app needs the panel built
(``ducky_app/frontend/ui_web/web/dist``), as ``build/build_exes.py`` leaves it.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Callable

APP = Path(__file__).resolve().parents[1] / "ducky_app"
sys.path.insert(0, str(APP))

from backend.util import proc_table  # noqa: E402

MB = 1 << 20
AGENTS = 8
AGENT_RATE = 10  # tool calls a second per agent during the load
BURST_S = 10.0  # the flat-out burst after it
CLICKS = ("appdata_overview", "list_agent_profiles", "list_conversations")
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def env_for(home: Path, rust_exe: Path) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DUCKY_", "UEFN_DUCKY_"))}
    env.update(LOCALAPPDATA=str(home), UEFN_DUCKY_DOCUMENTS_DIR=str(home / "Documents"), PYTHONDONTWRITEBYTECODE="1",
               DUCKY_BACKEND_EXE=str(rust_exe), DUCKY_WORKFLOW_SCHEDULER="off")
    return env


_SEED = r"""
from backend.store import db
from backend.store.repos import chats
db.connect()
for i in range(50):
    msgs = [{"role": "user" if j % 2 == 0 else "assistant", "content": f"message {j} of chat {i} " * 8} for j in range(20)]
    chats.conv_save("bench", {"id": f"bench-{i}", "title": f"Chat {i}", "created": 1.0 + i, "updated": 1.0 + i,
                              "provider": "fake", "model": "m"}, messages=msgs)
print(db.db_path())
"""


def seed(template: Path, rust_exe: Path) -> None:
    """One ducky.db with 50 chats of 20 messages, copied into every run's folder."""
    done = subprocess.run([sys.executable, "-c", _SEED], cwd=APP, env=env_for(template, rust_exe),
                          capture_output=True, text=True, creationflags=NO_WINDOW)
    if done.returncode:
        sys.exit(f"seeding failed:\n{done.stderr[-3000:]}")


def tree_now(pid: int) -> tuple[float, float, float]:
    """(working set MB, private MB, CPU seconds) of ``pid`` and everything it started."""
    procs = proc_table.table()
    rows = [procs[p] for p in proc_table.tree(procs, pid)]
    return sum(r.rss for r in rows) / MB, sum(r.private for r in rows) / MB, sum(r.cpu_s for r in rows)


def pct(values: list[float], q: float) -> float:
    values = sorted(values)
    return values[min(len(values) - 1, int(q * len(values)))] if values else float("nan")


class Http:
    """A backend as the page calls it: ``POST /__panel_api/<m>`` on its hello's origin, one
    kept connection per thread. ``proc`` is the backend; stdin's end tells it to quit."""

    proc: subprocess.Popen

    def __init__(self, hello: dict) -> None:
        self.hello = hello
        self.host = hello["origin"].split("//", 1)[1]
        self.local = threading.local()

    def _conn(self) -> http.client.HTTPConnection:
        conn = getattr(self.local, "conn", None)
        if conn is None:
            conn = self.local.conn = http.client.HTTPConnection(self.host, timeout=60)
        return conn

    def request(self, path: str, body: Any) -> Any:
        try:
            conn = self._conn()
            conn.request("POST", path, json.dumps(body), {"Content-Type": "application/json"})
            resp = conn.getresponse()
        except ConnectionError:  # a kept connection the server closed while idle: once more
            self.local.conn = None
            conn = self._conn()
            conn.request("POST", path, json.dumps(body), {"Content-Type": "application/json"})
            resp = conn.getresponse()
        data = json.loads(resp.read() or b"null")
        if resp.status != 200:
            raise RuntimeError(f"{path}: {resp.status} {data}")
        return data

    def call(self, method: str, *args: Any) -> Any:
        reply = self.request(f"/__panel_api/{method}", {"args": list(args)})
        if not reply.get("ok"):
            raise RuntimeError(f"{method}: {reply.get('error')}")
        return reply.get("result")

    def close(self) -> None:
        try:
            self.proc.stdin.close()
            self.proc.wait(15)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()


class Python(Http):
    """``python -m frontend --backend``, called as the page calls it: ``/__panel_api`` on the
    origin its hello names (the launcher's JSON lines on stdout carry only that hello here)."""

    name = "python"

    def __init__(self, env: dict[str, str]) -> None:
        self.env = env
        self.proc = subprocess.Popen([sys.executable, "-m", "frontend", "--backend"], cwd=APP, env=env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     creationflags=NO_WINDOW)
        for line in self.proc.stdout:
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("t") == "hello":
                break
        else:
            raise RuntimeError("the Python backend ended before its hello")
        # its events keep coming on stdout: read them so the pipe never fills
        threading.Thread(target=lambda: [None for _ in self.proc.stdout], daemon=True).start()
        super().__init__(msg)

    def tools(self) -> tuple[Callable[[], Any], list[Any]]:
        """The tool server (``bridge --shared-daemon``, which the app starts), and per agent the
        ``bridge --adapter`` relay an agent runs over stdio."""
        daemon = subprocess.Popen([sys.executable, "-m", "frontend", "bridge", "--shared-daemon"], cwd=APP, env=self.env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  creationflags=NO_WINDOW)
        started: list[Any] = [daemon]
        return (lambda: stdio_agent([sys.executable, "-m", "frontend", "bridge", "--adapter"], self.env, started)), started


class Rust(Http):
    """``Ducky-Backend``: its hello is its first stdout line."""

    name = "rust"

    def __init__(self, env: dict[str, str], exe: Path) -> None:
        self.env, self.exe = env, exe
        self.proc = subprocess.Popen([str(exe)], cwd=APP, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.DEVNULL, creationflags=NO_WINDOW)
        super().__init__(json.loads(self.proc.stdout.readline()))

    def tools(self) -> tuple[Callable[[], Any], list[Any]]:
        """Per agent ``Ducky-Backend mcp`` over stdio: it relays to the ``/mcp`` this backend
        published at start (in the run's own data folder)."""
        started: list[Any] = []
        return (lambda: stdio_agent([str(self.exe), "mcp"], self.env, started)), started


def stdio_agent(cmd: list[str], env: dict[str, str], started: list[Any]) -> Callable[[str, dict], dict]:
    """One agent's MCP process (``cmd``), initialized: ``ask(method, params)`` answers."""
    proc = subprocess.Popen(cmd, cwd=APP, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, creationflags=NO_WINDOW)
    started.append(proc)
    ids = iter(range(1, 1 << 30))

    def ask(method: str, params: dict) -> dict:
        rid = next(ids)
        proc.stdin.write((json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n").encode())
        proc.stdin.flush()
        for line in proc.stdout:
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("id") == rid:
                return msg
        raise RuntimeError(f"{cmd[-1]} ended")

    ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})
    return ask

def timed(fn: Callable[[], Any]) -> float:
    start = time.perf_counter()
    fn()
    return (time.perf_counter() - start) * 1000


def one_run(make: Callable[[], Any], idle_s: float, load_s: float) -> dict[str, float]:
    out: dict[str, float] = {}
    start = time.perf_counter()
    app = make()
    out["start_s"] = time.perf_counter() - start
    try:
        pid = app.proc.pid
        app.call("get_settings")  # the page's first call
        _, _, cpu0 = tree_now(pid)
        time.sleep(idle_s)
        ws, private, cpu1 = tree_now(pid)
        out.update(idle_ws_mb=ws, idle_private_mb=private, idle_cpu_pct=(cpu1 - cpu0) / idle_s * 100)

        for method in CLICKS:
            args = ("",) if method == "list_conversations" else ()
            lat = [timed(lambda: app.call(method, *args)) for _ in range(200)]
            out[f"{method}_p50_ms"], out[f"{method}_p95_ms"] = pct(lat, 0.5), pct(lat, 0.95)

        start = time.perf_counter()
        connect, extra = app.tools()
        first = connect()
        listed = first("tools/list", {})
        out["tools_first_list_s"] = time.perf_counter() - start
        out["tools_listed"] = len((listed.get("result") or {}).get("tools") or [])

        asks = [first] + [connect() for _ in range(AGENTS - 1)]

        def pids() -> list[int]:
            return [pid] + [p.pid for p in extra if p.poll() is None]

        def total() -> tuple[float, float, float]:
            rows = [tree_now(p) for p in pids()]
            return sum(r[0] for r in rows), sum(r[1] for r in rows), sum(r[2] for r in rows)

        def agents(span_s: float, pace_s: float) -> tuple[int, float, dict[str, list[float]], float, float]:
            """Every agent calls a tool each ``pace_s`` (0: back to back) for ``span_s``, every
            tenth call a ``tools/list`` too, while the page asks for its settings and plans.
            (tool calls, CPU %, page latencies, peak working set MB, peak private MB)."""
            stop = threading.Event()
            calls = [0] * AGENTS

            def agent(i: int) -> None:
                ask, due = asks[i], time.monotonic()
                while not stop.is_set():
                    ask("tools/call", {"name": "ducky_get_plan", "arguments": {"chat_id": f"bench-{i}"}})
                    if calls[i] % 10 == 0:
                        ask("tools/list", {})
                    calls[i] += 1
                    due += pace_s
                    stop.wait(max(0.0, due - time.monotonic()))

            workers = [threading.Thread(target=agent, args=(i,), daemon=True) for i in range(AGENTS)]
            _, _, cpu0 = total()
            began = time.monotonic()
            for w in workers:
                w.start()
            peak_ws = peak_private = 0.0
            page: dict[str, list[float]] = {"get_settings": [], "list_plans": []}
            next_sample = 0.0
            while time.monotonic() - began < span_s:
                for method, lat in page.items():
                    lat.append(timed(lambda: app.call(method)))
                if time.monotonic() >= next_sample:
                    ws, private, _ = total()
                    peak_ws, peak_private = max(peak_ws, ws), max(peak_private, private)
                    next_sample = time.monotonic() + 1.0
                time.sleep(0.05)
            _, _, cpu1 = total()
            span = time.monotonic() - began
            stop.set()
            for w in workers:
                w.join(30)
            return sum(calls), (cpu1 - cpu0) / span * 100, page, peak_ws, peak_private

        # the same work for both: AGENT_RATE tool calls a second per agent
        _, cpu, page, peak_ws, peak_private = agents(load_s, 1.0 / AGENT_RATE)
        out.update(load_peak_ws_mb=peak_ws, load_peak_private_mb=peak_private, load_cpu_pct=cpu)
        for method, lat in page.items():
            out[f"load_{method}_p50_ms"], out[f"load_{method}_p95_ms"] = pct(lat, 0.5), pct(lat, 0.95)
        # then as fast as each serves them: how much agent work it can take
        done, _, _, _, _ = agents(BURST_S, 0.0)
        out["max_tool_calls_per_s"] = done / BURST_S
        for p in extra:
            try:
                if p.stdin:
                    p.stdin.close()
                p.wait(10)
            except (OSError, subprocess.TimeoutExpired):
                p.kill()
    finally:
        app.close()
    return out


# measures where more is better; for the rest less is better
HIGHER_IS_BETTER = {"max_tool_calls_per_s", "tools_listed"}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--rust", type=Path, required=True, help="the build's Ducky-Backend executable")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--idle", type=float, default=60.0)
    parser.add_argument("--load", type=float, default=60.0)
    parser.add_argument("--json", type=Path, help="also write every run's numbers here")
    args = parser.parse_args(argv)
    rust_exe = args.rust.resolve()
    if not (APP / "frontend" / "ui_web" / "web" / "dist" / "index.html").is_file():
        sys.exit("the panel is not built: run build/build_exes.py (or npm run build in ui_web/web) first")

    results: dict[str, list[dict[str, float]]] = {"python": [], "rust": []}
    with tempfile.TemporaryDirectory(prefix="ducky-bench-") as tmp:
        template = Path(tmp) / "seed"
        seed(template, rust_exe)
        for n in range(args.runs):
            for name in ("python", "rust"):
                home = Path(tmp) / f"{name}-{n}"
                shutil.copytree(template, home)
                env = env_for(home, rust_exe)
                make = (lambda: Python(env)) if name == "python" else (lambda: Rust(env, rust_exe))
                row = one_run(make, args.idle, args.load)
                results[name].append(row)
                print(f"run {n + 1} {name}: " + ", ".join(f"{k}={v:.2f}" for k, v in row.items()), flush=True)
    if args.json:
        args.json.write_text(json.dumps(results, indent=1), encoding="utf-8")

    print("\n| measure | Python | Rust | Python ÷ Rust |\n|---|---|---|---|")
    regressions = []
    for key in results["python"][0]:
        py = statistics.median(r[key] for r in results["python"])
        rs = statistics.median(r[key] for r in results["rust"])
        good, bad = (rs, py) if key in HIGHER_IS_BETTER else (py, rs)
        ratio = good / bad if bad else (float("inf") if good else 1.0)
        print(f"| {key} | {py:.2f} | {rs:.2f} | {'Rust 0' if ratio == float('inf') else f'{ratio:.1f}x'} |")
        if ratio < 1 and key != "tools_listed":
            regressions.append(key)
    print("\nRust slower on: " + (", ".join(regressions) if regressions else "nothing"))
    return 1 if regressions else 0


if __name__ == "__main__":
    raise SystemExit(main())
