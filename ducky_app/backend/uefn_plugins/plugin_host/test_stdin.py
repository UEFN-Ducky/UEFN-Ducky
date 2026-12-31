"""The launcher's pipe must not sit on standard input.

Nov 21 2026: a process whose launcher pipe stayed silent never served a request. Its main
thread was in a read on standard input; numpy's first import on another thread waited for
that read (its OpenBLAS start-up code touches standard input and needs the C runtime's lock
on descriptor 0), holding Windows' loader lock, so every Thread.start() in the process hung
too. The launcher writes only for a request, so the process stalls for as long as it is quiet.
"""

from __future__ import annotations

import inspect
import json
import os
import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest

from backend.uefn_plugins.plugin_host import sidecar, stdin

DUCKY_APP = Path(__file__).resolve().parents[3]

_QUIET_PIPE_S = 3.0

_QUIET_PIPE_CHILD = textwrap.dedent(
    """
    import json, subprocess, sys, threading, time

    from backend.uefn_plugins.plugin_host.stdin import private_stdin

    out = {}
    done, reading = threading.Event(), threading.Event()

    def work():
        reading.wait(60)
        time.sleep(0.5)  # the main thread is inside its read on the pipe by now
        t = time.perf_counter()
        import numpy  # noqa: F401
        out["numpy_s"] = time.perf_counter() - t
        t = time.perf_counter()
        thread = threading.Thread(target=lambda: None)
        thread.start()
        thread.join()
        out["thread_s"] = time.perf_counter() - t
        ran = subprocess.run([sys.executable, "-c", "print(7)"], capture_output=True, timeout=60)
        out["child_said"] = ran.stdout.decode().strip()
        done.set()

    threading.Thread(target=work, daemon=True).start()
    stream = private_stdin()
    out["moved"] = stream is not None
    open(sys.argv[1] + ".reading", "w").close()  # the parent's quiet time starts here
    reading.set()
    t0 = time.perf_counter()
    line = (stream or sys.stdin.buffer).readline()
    out["read_s"] = time.perf_counter() - t0
    out["line"] = line.decode().strip()
    done.wait(60)
    out["standard_input_now"] = sys.stdin.buffer.read().decode()
    with open(sys.argv[1], "w", encoding="utf-8") as fh:
        json.dump(out, fh)
    """
)


@pytest.mark.skipif(sys.platform != "win32", reason="the C runtime's descriptor lock and loader lock are Windows'")
def test_a_silent_launcher_pipe_holds_no_library_load_and_no_thread_start(tmp_path) -> None:
    pytest.importorskip("numpy")
    # The installed plugin host is a windowed program: use the windowed interpreter when there is one.
    windowed = Path(sys.executable).with_name("pythonw.exe")
    result = tmp_path / "result.json"
    env = dict(os.environ, PYTHONPATH=str(DUCKY_APP), DUCKY_SANDBOX="1")
    child = subprocess.Popen(
        [str(windowed if windowed.is_file() else sys.executable), "-c", _QUIET_PIPE_CHILD, str(result)],
        cwd=str(DUCKY_APP), env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    reading = Path(f"{result}.reading")
    try:
        # The quiet time starts once the child is at its read. Counted from its start, a busy
        # PC's slow start-up took 2.2 of the 3 s and the read was pending 0.8 s (Dec 2026).
        deadline = time.monotonic() + 60
        while not reading.exists() and child.poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        time.sleep(_QUIET_PIPE_S)  # the launcher says nothing: no request
        child.stdin.write(b'{"t":"bye"}\n')
        child.stdin.flush()
        _, err = child.communicate(timeout=120)
    finally:
        if child.poll() is None:
            child.kill()
    assert result.is_file(), err.decode("utf-8", "replace")
    out = json.loads(result.read_text(encoding="utf-8"))
    assert out["moved"] is True
    # The read really was pending the whole quiet time, and the message still arrived through it.
    assert out["read_s"] >= _QUIET_PIPE_S - 1.0 and out["line"] == '{"t":"bye"}'
    # Read through descriptor 0, numpy's import took as long as the pipe was quiet (5.0 of 5 s).
    assert out["numpy_s"] < _QUIET_PIPE_S - 1.5, out
    assert out["thread_s"] < 1.0, out
    # Standard input is NUL now, and a valid handle: child processes still start.
    assert out["standard_input_now"] == "" and out["child_said"] == "7"


def test_the_plugin_host_reads_the_launcher_through_the_private_pipe() -> None:
    assert "pipe = private_stdin()" in inspect.getsource(sidecar.main)
    if sys.platform != "win32":
        assert stdin.private_stdin() is None
