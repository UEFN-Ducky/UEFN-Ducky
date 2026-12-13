"""The backend gives freed memory back: big answers must not leave its private bytes up.

Runs the shipped path, ``Ducky-Launcher --backend`` (its allocator is set in
``native_launcher/app/src/main.rs``), on an isolated data folder.
"""

from __future__ import annotations

import http.client
import json
import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

from tests.perf.test_process_budgets import BACKEND_BUDGET_MB, _isolated, _tail, private_mb, within_budget

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API"),
]

BIG_CALLS = 200
ANSWER_MB = 5
SETTLE_S = 10.0
# Without the heap's give-back (app/src/main.rs) this run keeps ~32 MB of its ~33 MB peak.
GIVE_BACK_MB = 15
_TARGET = Path(__file__).resolve().parents[2] / "native_launcher" / "target"


def launcher_exe() -> Path | None:
    """Ducky-Launcher as CI builds it (``DUCKY_LAUNCHER_EXE``) or a local build."""
    given = os.environ.get("DUCKY_LAUNCHER_EXE")
    found = [Path(given)] if given else []
    found += [_TARGET / profile / "Ducky-Launcher.exe" for profile in ("release", "debug")]
    return next((exe for exe in found if exe.is_file()), None)


class _Backend:
    def __init__(self, port: int, appdata: Path | None = None) -> None:
        self.conn = http.client.HTTPConnection("127.0.0.1", port, timeout=300)
        self.appdata = appdata

    def headers(self) -> dict[str, str]:
        """Content type and host, plus the local secret when this Ducky wrote one."""
        try:
            secret = (self.appdata / "run" / "local_secret").read_text(encoding="utf-8").strip() if self.appdata else ""
        except OSError:
            secret = ""
        return {"content-type": "application/json", "host": "127.0.0.1", **({"x-ducky-local-secret": secret} if secret else {})}

    def post(self, path: str, body: object) -> object:
        self.conn.request("POST", path, json.dumps(body), self.headers())
        reply = self.conn.getresponse()
        return json.loads(reply.read() or b"null")


def test_backend_gives_memory_back_after_big_calls(tmp_path: Path) -> None:
    exe = launcher_exe()
    if exe is None:
        pytest.skip("Ducky-Launcher is not built")
    log = tmp_path / "backend.log"
    out = open(log, "wb")  # noqa: SIM115
    env = _isolated(tmp_path, exe, DUCKY_PLUGIN_HOST="off")
    proc = subprocess.Popen(
        [str(exe), "--backend", "--port", "0"], cwd=str(tmp_path), env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=out, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    backend: _Backend | None = None
    try:
        hello = json.loads(proc.stdout.readline() or b"{}")
        assert hello.get("port"), _tail(log)
        backend = _Backend(int(hello["port"]), Path(env["LOCALAPPDATA"]) / "UEFN-Ducky" if env.get("LOCALAPPDATA") else None)
        # One chat whose full transcript is about ANSWER_MB in small pieces (a long agent turn's
        # tool calls): the heap blocks under 1 MB are the ones Windows kept on Dec 10.
        small = 2500
        messages = [{"role": "user", "content": "go"}] + [
            {"role": "assistant", "content": f"step {n}", "blocks": [{"type": "tool_call", "status": "success", "name": "workspace_read_file",
             "arguments": {"path": f"f{n}.txt"}, "result": {"data": f"{n} " + "x" * small}}]} for n in range(ANSWER_MB * 1024 * 1024 // small)]
        saved = backend.post("/__rs/store/chats/conv_save", {"project_id": "_no_project", "doc": {"id": "conv-big", "title": "big", "updated": time.time()}, "messages": messages})
        assert saved.get("ok"), saved
        load = {"args": ["conv-big", None, None, True]}
        first = backend.post("/__panel_api/load_messages", load)
        assert len(json.dumps(first)) >= ANSWER_MB * 1024 * 1024 * 0.9, "the answer is not big"
        time.sleep(2.0)
        start = private_mb(proc.pid)
        peak = start
        for i in range(BIG_CALLS):
            backend.post("/__panel_api/load_messages", load)
            if i % 20 == 0:
                peak = max(peak, private_mb(proc.pid))
        peak = max(peak, private_mb(proc.pid))
        time.sleep(SETTLE_S)
        after = private_mb(proc.pid)
        print(f"backend: start {start:.0f} MB, peak {peak:.0f} MB, {SETTLE_S:.0f} s later {after:.0f} MB private")
        assert proc.poll() is None, _tail(log)
        assert after <= start + GIVE_BACK_MB, f"backend kept {after - start:.0f} MB after {BIG_CALLS} big calls"
        within_budget(f"backend at its peak over {BIG_CALLS} big calls", peak, BACKEND_BUDGET_MB)
    finally:
        if backend is not None:
            backend.conn.close()
        if proc.stdin is not None:
            proc.stdin.close()  # the launcher went away: the backend ends
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=10)
        if proc.stdout is not None:
            proc.stdout.close()
        out.close()
