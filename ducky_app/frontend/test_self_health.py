"""ducky_health / ducky_self_care: Ducky names why it (or the PC) is slow and fixes its own part."""

from __future__ import annotations

import json
import os

import pytest

from frontend import self_health


def test_snapshot_has_every_part_and_findings():
    snap = self_health.snapshot()
    assert snap["ok"] is True
    for key in ("app", "helpers", "other_ducky_processes", "uefn", "pc", "sandboxes", "terminals", "storage",
                "findings"):
        assert key in snap, key
    assert snap["app"]["memory_mb"] > 0 and snap["app"]["threads"] > 0
    assert snap["pc"]["memory_total_gb"] > 0 and snap["pc"]["top_apps"]
    assert snap["findings"] and all({"severity", "what", "why", "fix"} <= set(f) for f in snap["findings"])
    json.dumps(snap, default=str)


def test_checks_at_the_same_time_share_one_folder_walk(tmp_path, monkeypatch):
    import threading
    import time

    walks: list[str] = []

    def slow_walk(path):
        walks.append(path.name)
        time.sleep(0.05)
        return 1.0

    monkeypatch.setattr(self_health, "_app_dir", lambda: tmp_path)
    monkeypatch.setattr(self_health, "_folder_mb", slow_walk)
    monkeypatch.setattr(self_health, "_storage_seen", {"at": 0.0, "folders": {}})
    threads = [threading.Thread(target=self_health._storage) for _ in range(3)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert len(walks) == 6  # chats, sandboxes, cache, perf, logs, tools: once, not three times


def _base() -> dict:
    return {"app": {"cpu_percent": 1, "memory_mb": 300, "private_mb": 280, "handles": 900},
            "pc": {"cpus": 8, "memory_used_percent": 40, "memory_total_gb": 64, "top_apps": []},
            "helpers": [], "other_ducky_processes": [], "uefn": [], "sandboxes": {}, "terminals": {}, "storage": {}}


def test_agents_that_loaded_their_own_tool_server_are_named(tmp_path, monkeypatch):
    """Nov 17 2026: 91 of them had piled up over a week (40-90 s each) and no check showed one."""
    import time

    monkeypatch.setattr(self_health, "_app_dir", lambda: tmp_path)
    assert self_health.tool_fallbacks() == {"count": 0, "last_hour": 0, "reason": ""}
    now = time.time()
    rows = [{"at": now - 7200, "slot": "0", "reason": "old"}, {"at": now - 60, "slot": "0", "reason": "one"},
            {"at": now - 5, "slot": "0", "reason": "it took the connection but did not answer in 10 s (pid 7)"}]
    (tmp_path / "shared_mcp_fallbacks.json").write_text(json.dumps({"count": 91, "recent": rows}), encoding="utf-8")
    falls = self_health.tool_fallbacks()
    assert falls["count"] == 91 and falls["last_hour"] == 2 and "did not answer" in falls["reason"]
    snap = _base()
    snap["tool_fallbacks"] = falls
    found = [f for f in self_health.findings(snap) if "tool server" in f["what"]]
    assert found and found[0]["severity"] == "medium" and "did not answer" in found[0]["why"]
    # A file from before the latest ones were kept still counts its last one.
    (tmp_path / "shared_mcp_fallbacks.json").write_text(json.dumps({"count": 3, "last_at": now - 30, "reason": "r"}),
                                                        encoding="utf-8")
    assert self_health.tool_fallbacks()["last_hour"] == 1
    assert not [f for f in self_health.findings(_base()) if "tool server" in f["what"]]


def test_a_frozen_window_and_a_call_flood_are_named():
    snap = _base()
    snap["ui_last_hour"] = {"ui_stalls": 1200, "ui_stall_p95_ms": 1063.2,
                            "top_ui_calls": [["browser_pane_set_bounds", 4333], ["get_settings", 70]]}
    whats = [f["what"] for f in self_health.findings(snap)]
    assert any("froze 1200 times" in w for w in whats)
    assert any("browser_pane_set_bounds 4333 times" in w for w in whats)
    assert not any("get_settings" in w for w in whats)
    assert self_health.findings(_base())[0]["severity"] == "ok"
    # Few freezes, but each over a second, is still a frozen window.
    snap["ui_last_hour"] = {"ui_stalls": 45, "ui_stall_p95_ms": 3016.8, "top_ui_calls": []}
    assert any("froze 45 times" in f["what"] for f in self_health.findings(snap))


def _spin(stop, busy_ms: float = 100.0) -> None:
    import time

    while not stop.is_set():
        end = time.perf_counter() + busy_ms / 1000
        while time.perf_counter() < end:
            pass
        if busy_ms < 100:
            time.sleep((100 - busy_ms) / 1000)


def test_a_busy_thread_is_named_and_a_quiet_one_is_not():
    import threading
    import time

    # A spinning thread and a nearly idle one: on a busy PC a 25% spinner got under the 20%
    # bar (the other processes took its core), so the gap is wide enough for any load.
    stop = threading.Event()
    threads = [threading.Thread(target=_spin, args=(stop, ms), name=name, daemon=True)
               for name, ms in (("ca-stdout-test", 100.0), ("quiet-test", 2.0))]
    for t in threads:
        t.start()
    try:
        before, t0 = self_health._thread_times(), time.monotonic()
        time.sleep(2.0)
        hot = self_health.hot_threads(before, self_health._thread_times(), time.monotonic() - t0)
    finally:
        stop.set()
        for t in threads:
            t.join()
    row = next(r for r in hot if r["name"] == "ca-stdout-test")
    assert row["share"] >= 0.2 and row["where"] == "test_self_health.py:_spin"
    assert row["stack"][0].startswith("_spin (test_self_health.py:")
    assert all(r["name"] != "quiet-test" for r in hot) and len(hot) <= 5
    snap = _base()
    snap["app"]["hot_threads"] = [dict(row, share=0.3)]
    warm = [f for f in self_health.findings(snap) if "ca-stdout-test" in f["what"]]
    assert [f["severity"] for f in warm] == ["medium"]
    snap["app"]["hot_threads"] = [dict(row, share=0.8)]
    first = self_health.findings(snap)[0]
    assert first["severity"] == "high" and "ca-stdout-test" in first["what"] and "_spin" in first["what"]


def test_core_wait_percentiles():
    stats = self_health.core_wait_stats([float(v) for v in range(100, 0, -1)])
    assert stats == {"p50": 50.0, "p95": 95.0, "max": 100.0, "samples": 100}
    assert self_health.core_wait_stats([])["samples"] == 0


def test_the_core_wait_meter_stops_when_no_health_check_asks_for_it(monkeypatch):
    """perf.sample hot:core_wait (Nov 16 2026): once started it woke 100 times a second for good."""
    monkeypatch.setattr(self_health, "CORE_WAIT_KEEP_S", 0.2)
    self_health.start_core_wait()
    thread = self_health._CoreWait.thread
    assert thread is not None and thread.is_alive()
    thread.join(5)
    assert not thread.is_alive()
    self_health.start_core_wait()  # the next health check starts it again
    assert self_health._CoreWait.thread is not thread and self_health._CoreWait.thread.is_alive()
    self_health._CoreWait.thread.join(5)


def test_core_wait_findings():
    def severity(p95):
        snap = _base()
        snap["app"]["core_wait_ms"] = {"p50": 1, "p95": p95, "max": p95, "samples": 6000}
        return [f["severity"] for f in self_health.findings(snap) if "Python core" in f["what"]]

    assert severity(60) == ["high"] and severity(30) == ["medium"] and severity(5) == []


def test_piled_up_window_calls_are_named():
    snap = _base()
    snap["app"]["inflight"] = [{"source": "bridge", "method": "group_members", "count": 25, "oldest_s": 3.9},
                               {"source": "bridge", "method": "get_version", "count": 1, "oldest_s": 0.1}]
    piled = [f for f in self_health.findings(snap) if "piling up" in f["what"]]
    assert len(piled) == 1 and piled[0]["severity"] == "medium"
    assert "group_members ×25" in piled[0]["what"] and "get_version" not in piled[0]["what"]


def test_snapshot_shows_the_registry(monkeypatch):
    from frontend.ui_web import inflight

    monkeypatch.setattr(inflight, "top", lambda n=5: [{"source": "bridge", "method": "group_members", "count": 25,
                                                        "oldest_s": 1.0}])
    monkeypatch.setattr(inflight, "total", lambda: 25)
    app = self_health.snapshot()["app"]
    assert app["inflight_total"] == 25 and app["inflight"][0]["method"] == "group_members" and app["threads"] > 0


def test_a_healthy_app_says_nothing_is_wrong():
    out = self_health.findings(_base())
    assert [f["severity"] for f in out] == ["ok"]


def test_findings_name_the_cause_and_its_fix():
    snap = _base()
    snap["app"].update(cpu_percent=240, private_mb=3500, handles=40000)
    snap["other_ducky_processes"] = [{"pid": 9, "memory_mb": 120, "orphan": True}]
    snap["sandboxes"] = {"programs": [{"name": "node.exe", "memory_mb": 2048, "cpu_percent": 10}]}
    snap["terminals"] = {"agent_owned": 9}
    snap["uefn"] = [{"name": "UnrealEditorFortnite.exe", "private_mb": 45 * 1024, "memory_mb": 23 * 1024}]
    text = json.dumps(self_health.findings(snap))
    assert "stop_orphan_bridges" in text and "stop_sandbox" in text and "close_idle_terminals" in text
    assert "ducky_perf_report" in text and "ducky_memory_report" in text
    assert "reopen UEFN" in text and "not Ducky" in text
    assert self_health.findings(snap)[0]["severity"] == "high"


def test_a_full_pc_that_is_not_ducky_says_so():
    snap = _base()
    snap["pc"].update(memory_used_percent=96, top_apps=[{"name": "UnrealEditorFortnite.exe", "memory_mb": 46000}])
    out = self_health.findings(snap)
    assert out[0]["severity"] == "high"
    assert "UnrealEditorFortnite.exe" in out[0]["why"] and "not Ducky" in out[0]["why"]


# Freeing memory collects what earlier tests left open (a database connection): their
# leftover, not this action's.
@pytest.mark.filterwarnings("ignore::ResourceWarning")
@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_self_care_actions():
    assert self_health.self_care("collect_garbage")["ok"] is True
    stopped = self_health.self_care("stop_sandbox", "all")
    assert stopped["ok"] is True and stopped["app_memory_mb"]["before"] > 0
    assert self_health.self_care("trim_caches")["ok"] is True
    assert self_health.self_care("prune_sandboxes")["ok"] is True
    assert self_health.self_care("format_disk")["ok"] is False


def test_orphan_bridges_only_stop_tool_servers_whose_parent_is_gone(monkeypatch):
    from backend.util import proc_table

    def proc(pid, name, ppid, started=100.0):
        return proc_table.Proc(pid, ppid, name, 1 << 20, 1 << 20, 1, 1, 0.0, started)

    procs = {p.pid: p for p in (
        proc(1, "System", 0, 1.0),
        proc(11, "UEFN-Ducky-Bridge.exe", 999999),  # orphan
        proc(12, "UEFN-Ducky-Bridge.exe", 999999),  # shared daemon: kept
        proc(13, "UEFN-Ducky.exe", 999999),  # an app: kept
        proc(14, "UEFN-Ducky-Bridge.exe", 1),  # parent alive: kept
        proc(15, "notepad.exe", 999999),  # not Ducky: never looked at
        proc(16, "UEFN-Ducky-Bridge.exe", 17, 50.0),  # its parent's pid now belongs to a newer process
        proc(17, "explorer.exe", 1, 90.0),
    )}
    cmds = {11: ["x", "bridge", "--port", "4200"], 12: ["x", "bridge", "--shared-daemon"], 13: ["x"],
            14: ["x", "bridge", "--adapter"], 16: ["x", "bridge", "--adapter"]}
    asked, stopped = [], []
    monkeypatch.setattr(proc_table, "table", lambda: procs)
    monkeypatch.setattr(self_health, "_cmdline", lambda pid: (asked.append(pid), (cmds[pid], ""))[1])
    monkeypatch.setattr(self_health, "_terminate", lambda pid, name: (stopped.append(pid), True)[1])
    out = self_health.self_care("stop_orphan_bridges")
    assert [s["pid"] for s in out["stopped"]] == [11, 16] == stopped
    assert 15 not in asked and 14 not in asked  # command lines only for Ducky's orphaned processes


def test_free_ducky_memory_stops_leftovers_and_spares_live_work(monkeypatch):
    from backend.sandbox import service
    from backend.util import proc_table
    from frontend.ui_web import terminal

    def proc(pid, name, ppid, mb):
        return proc_table.Proc(pid, ppid, name, mb << 20, mb << 20, 1, 1, 0.0, 100.0)

    procs = {p.pid: p for p in (
        proc(1, "System", 0, 1),
        proc(11, "UEFN-Ducky-Bridge.exe", 999999, 900),  # orphaned bridge: stopped
        proc(14, "UEFN-Ducky-Bridge.exe", 1, 700),  # a live agent's bridge: kept
        proc(20, "UnrealEditorFortnite.exe", 999999, 9000),  # never Ducky's to stop
    )}
    stopped, sandbox_stops, terminal_calls = [], [], []
    monkeypatch.setattr(proc_table, "table", lambda: procs)
    monkeypatch.setattr(self_health, "_cmdline", lambda pid: (["x", "bridge", "--adapter"], ""))
    monkeypatch.setattr(self_health, "_terminate", lambda pid, name: (stopped.append(pid), True)[1])
    monkeypatch.setattr(self_health, "_running_chats", lambda: {"busy-chat"})
    monkeypatch.setattr(self_health, "_trim_caches", lambda: 0.0)
    monkeypatch.setattr(self_health, "_trim_webview", lambda beat: "")
    monkeypatch.setattr(self_health, "_stop_idle_plugin_workers", lambda: [])

    class _Terms:
        def close_idle_agent_terminals(self, now=None, running=None):
            terminal_calls.append(running)
            return ["t-done-1", "t-done-2"]  # the manager keeps terminals with a running command

    monkeypatch.setattr(terminal, "get_terminal_manager", lambda: _Terms())
    monkeypatch.setattr(service, "all_programs", lambda: [
        {"conv_id": "busy-chat", "pid": 31, "name": "vite", "memory_mb": 300},
        {"conv_id": "done-chat", "pid": 32, "name": "npm run dev", "memory_mb": 500}])
    monkeypatch.setattr(service, "stop", lambda conv, pid=0: sandbox_stops.append((conv, pid)) or {"ok": True})
    out = self_health.free_ducky_memory()
    assert stopped == [11]
    assert sandbox_stops == [("done-chat", 32)]
    assert terminal_calls == [{"busy-chat"}]
    assert out["did"] == ["1 leftover bridge", "2 idle terminals", "1 abandoned sandbox program"]
    assert out["freed_mb"] >= 1400
    assert self_health.self_care("format_disk")["ok"] is False and "free_ducky_memory" in self_health.ACTIONS


def test_idle_plugin_workers_are_stopped_and_busy_or_foreign_ones_are_not(monkeypatch):
    import os

    from backend.util import proc_table

    me, now = os.getpid(), 100_000.0

    def proc(pid, name, ppid, size_mb, started=now - 3600):
        return proc_table.Proc(pid, ppid, name, size_mb << 20, size_mb << 20, 1, 1, 0.0,
                               1.0 if pid == me else started)

    forge = "C:/Users/x/AppData/Local/UEFN-Ducky/uefn_plugins/forge/forge-engine/worker.py"
    procs = {p.pid: p for p in (
        proc(me, "UEFN-Ducky.exe", 1, 400),
        proc(11, "python.exe", me, 725), proc(12, "python.exe", me, 725),  # idle Forge workers
        proc(13, "blender.exe", 11, 300),  # a worker's own child: stopped with it
        proc(14, "python.exe", me, 725),  # busy: in a call
        proc(15, "python.exe", me, 200),  # a child that runs no plugin
        proc(16, "claude.exe", me, 300),  # an agent CLI whose arguments name the plugin folder
        proc(17, "python.exe", 999, 725),  # a plugin worker that isn't Ducky's
        proc(18, "python.exe", me, 725, started=now - 120),  # young and never called: kept
    )}
    cmds = {11: ["python.exe", forge], 12: ["python.exe", forge], 13: ["blender.exe", "-b"], 14: ["python.exe", forge],
            15: ["python.exe", "C:/tools/script.py"], 16: ["claude.exe", "--add-dir", forge],
            17: ["python.exe", forge], 18: ["python.exe", forge]}
    monkeypatch.setattr(self_health, "_cmdline", lambda pid: (cmds.get(pid, []), ""))
    cpu = {14: 37.0}
    rows = self_health.idle_plugin_workers(procs, cpu, now=now, last_used={})
    assert [(r["pid"], r["plugin"]) for r in rows] == [(11, "forge"), (12, "forge")]
    assert rows[0]["tree"] == [11, 13] and rows[0]["mb"] == 1025
    # A call 2 minutes ago keeps them; 40 minutes ago doesn't.
    assert self_health.idle_plugin_workers(procs, cpu, now=now, last_used={"forge": now - 120}) == []
    assert len(self_health.idle_plugin_workers(procs, cpu, now=now, last_used={"forge": now - 2400})) == 2

    stopped = []
    monkeypatch.setattr(proc_table, "sample", lambda interval=1.0: (procs, cpu))
    monkeypatch.setattr(self_health, "_plugin_last_used", lambda: {})
    monkeypatch.setattr(self_health.time, "time", lambda: now)
    monkeypatch.setattr(self_health, "_terminate_tree", lambda pid, name: (stopped.append(pid), True)[1])
    monkeypatch.setattr(self_health, "_stop_orphan_bridges", lambda: [])
    monkeypatch.setattr(self_health, "_trim_caches", lambda: 0.0)
    monkeypatch.setattr(self_health, "_close_idle_terminals", lambda running: [])
    monkeypatch.setattr(self_health, "_stop_abandoned_sandboxes", lambda running: [])
    monkeypatch.setattr(self_health, "_trim_webview", lambda beat: "")
    out = self_health.free_ducky_memory()
    assert stopped == [11, 12]
    assert out["did"] == ["2 idle Forge workers"] and out["freed_mb"] >= 1750


def test_the_oom_chats_idle_ducky_is_never_nothing_wrong(monkeypatch):
    """Nov 5 2026: ducky_health said 'Nothing in Ducky looks wrong' while Ducky held 9-10 GB."""
    from backend.util import proc_table

    me, mb = 100, 1 << 20

    def proc(pid, name, ppid, size_mb):
        return proc_table.Proc(pid, ppid, name, size_mb * mb, size_mb * mb, 1, 1, 0.0, 100.0 if pid == me else 200.0)

    rows = [proc(me, "UEFN-Ducky.exe", 1, 1350), proc(1, "explorer.exe", 0, 50),
            proc(101, "UEFN-Ducky.exe", me, 1120),  # agent host
            proc(102, "UEFN-Ducky-Bridge.exe", 1, 932), proc(103, "UEFN-Ducky-Bridge.exe", 1, 722),  # 2 shared servers
            proc(104, "msedgewebview2.exe", me, 978), proc(105, "msedgewebview2.exe", 104, 331),
            proc(106, "claude.exe", 101, 200)]
    rows += [proc(110 + i, "python.exe", me, 725) for i in range(4)]  # Forge workers, 2.9 GB
    rows += [proc(200 + i, "conhost.exe", me, 6) for i in range(20)]
    rows.append(proc(300, "UnrealEditorFortnite.exe", 1, 12000))  # never Ducky's
    procs = {p.pid: p for p in rows}
    forge = ["python.exe", "C:/Users/x/AppData/Local/UEFN-Ducky/plugins/uefn-plugin-forge/worker.py"]
    monkeypatch.setattr(self_health, "_cmdline", lambda pid: (forge, "") if 110 <= pid < 114 else ([], ""))
    known = {101: ("agent host", "C:/Ducky/1.2.470/UEFN-Ducky.exe"),
             102: ("shared tool server", "C:/Ducky/1.2.470/UEFN-Ducky-Bridge.exe"),
             103: ("shared tool server", "C:/Ducky/1.2.470/UEFN-Ducky-Bridge.exe")}
    dt = self_health.ducky_footprint(procs, me, known, {101}, idle=True, now=10_000.0,
                                     last_used={"forge": 10_000.0 - 40 * 60})
    assert dt["parts"]["plugin_workers"] == 2900 and dt["parts"]["tool_servers"] == 1654
    assert dt["parts"]["app"] == 1350 and dt["parts"]["agent_hosts"] == 1120 and dt["conhosts"] == 20
    assert 300 not in [b["pid"] for b in dt["big_idle_processes"]]
    snap = _base()
    snap["pc"]["memory_total_gb"] = 32
    snap["ducky_total"] = dt
    out = self_health.findings(snap)
    whats = [f["what"] for f in out if f["severity"] == "high"]
    assert not any("Nothing in Ducky looks wrong" in f["what"] for f in out)
    assert any(w.startswith("Ducky uses 8.5 GB: app 1.32 GB, agent hosts 1.09 GB, tool servers 1.62 GB") and "plugin workers 2.83 GB" in w and "20 conhosts" in w for w in whats)
    assert any("hold over 500 MB while no turn runs" in w and "UEFN-Ducky.exe (app)" in w for w in whats)
    assert any("2 shared tool servers of one version (1.2.470)" in w and "(1 expected)" in w for w in whats)
    assert any(w.startswith("forge plugin workers: 4 processes") and "unused 40 min" in w for w in whats)
    assert any("20 console hosts" in w for w in whats)
    assert "free_ducky_memory" in json.dumps(out)
    # A small idle Ducky: its total is reported, and nothing is wrong.
    small = self_health.ducky_footprint({me: proc(me, "UEFN-Ducky.exe", 1, 380)}, me, idle=True, last_used={})
    snap["ducky_total"] = small
    sev = [(f["severity"], f["what"]) for f in self_health.findings(snap)]
    assert ("ok", "Ducky uses 0.4 GB: app 380 MB.") in sev and all(s == "ok" for s, _ in sev)


def test_a_look_reads_the_process_table_not_each_process(monkeypatch):
    """A busy PC answered psutil's per-process questions in 50-120 ms each: one look at
    ~700 processes took minutes. The snapshot reads one table (twice, for CPU) and asks
    only Ducky's own processes for their command lines."""
    import psutil

    from backend.util import proc_table

    def refuse(*_a, **_k):
        raise AssertionError("per-process scan of the whole PC")

    monkeypatch.setattr(psutil, "process_iter", refuse)
    tables = []
    real = proc_table.table
    monkeypatch.setattr(proc_table, "table", lambda: (tables.append(real()), tables[-1])[1])
    asked = []
    monkeypatch.setattr(self_health, "_cmdline", lambda pid: (asked.append(pid), ([], ""))[1])
    snap = self_health.snapshot()
    assert snap["ok"] and snap["app"]["threads"] > 0 and snap["pc"]["processes"] > 20
    assert len(tables) == 2
    # Judge by the tables the snapshot read (processes come and go after it): only Ducky's
    # own processes (at most 20 rows) and Python children in its tree (plugin workers).
    seen = {**tables[0], **tables[1]}
    ducky = {pid for pid, p in seen.items() if self_health._ducky_named(p)}
    workers = {pid for pid in proc_table.tree(seen, os.getpid())
               if seen[pid].name.lower().startswith(("python", "pythonw"))}
    assert set(asked) <= ducky | workers
    assert len(asked) <= min(20, len(ducky)) + len(workers)


def test_tools_ask_the_window_from_an_agents_tool_server(monkeypatch):
    from backend.tools.core import self_care_tools
    from frontend.ui_web.agent_turns.testing import patch_turns

    patch_turns(monkeypatch, "_in_bridge_process", lambda: False)
    monkeypatch.setattr(self_health, "snapshot", lambda detail=False: {"ok": True, "detail": detail})
    assert json.loads(self_care_tools.ducky_health(detail=True)) == {"ok": True, "detail": True}
    monkeypatch.setattr(self_health, "self_care", lambda action, target="": {"ok": True, "action": action})
    assert json.loads(self_care_tools.ducky_self_care("collect_garbage"))["action"] == "collect_garbage"


class _FakeSupervisor:
    def snapshot(self):
        return [{"slot": 0, "pid": 4120, "agents": 4, "connected": True, "alive": True},
                {"slot": 1, "pid": 4121, "agents": 1, "connected": False, "alive": True}]


def test_health_lists_every_agent_host(monkeypatch):
    from backend.util import proc_table
    from frontend.agent_host import supervisor

    monkeypatch.setattr(supervisor, "get", lambda: None)
    assert self_health.agent_hosts({}, {}) == []  # no supervisor started yet

    procs = {4120: proc_table.Proc(4120, 1, "UEFN-Ducky.exe", 430 * 1024 * 1024, 410 * 1024 * 1024, 20, 0, 0.0, 0.0)}
    rows = self_health.agent_hosts(procs, {4120: 31.0}, sup=_FakeSupervisor())
    assert [r["slot"] for r in rows] == [0, 1]
    assert rows[0] == {"slot": 0, "pid": 4120, "agents": 4, "connected": True, "alive": True,
                       "cpu_percent": 31.0, "memory_mb": 430.0}
    assert rows[1]["memory_mb"] is None and rows[1]["cpu_percent"] == 0.0


def test_health_names_agent_host_processes():
    assert self_health._role(["UEFN-Ducky.exe", "agent-host", "--slot", "0", "--pipe", "p"]) == "agent host"
    assert self_health._role(["python.exe", "-m", "frontend", "agent-host", "--slot", "1", "--pipe", "p"]) == "agent host"
    assert self_health._role(["UEFN-Ducky.exe"]) == "app"
    # a process Ducky started for work of its own is not a second app
    assert self_health._role(["UEFN-Ducky.exe", "--multiprocessing-fork", "parent_pid=7", "pipe_handle=9"]) == "worker"


def test_a_plugins_own_worker_is_counted_as_that_plugins_not_as_a_tool_server(monkeypatch, tmp_path):
    """Nov 20 2026: City Builder runs its work in a process of its own (UEFN-Ducky.exe started
    by Ducky). It names itself in plugin_local/<plugin>/worker-*.json."""
    from backend.util import proc_table

    me, mb = 100, 1 << 20

    def proc(pid, name, ppid, size_mb):
        return proc_table.Proc(pid, ppid, name, size_mb * mb, size_mb * mb, 1, 1, 0.0, 200.0)

    procs = {p.pid: p for p in (proc(me, "UEFN-Ducky.exe", 1, 236), proc(1, "explorer.exe", 0, 50),
                                proc(120, "UEFN-Ducky.exe", me, 1161),  # City Builder's worker
                                proc(121, "UEFN-Ducky.exe", me, 40),  # Ducky's own text-comparison worker
                                proc(130, "UEFN-Ducky-Bridge.exe", 1, 180))}
    folder = tmp_path / "plugin_local" / "road-network"
    folder.mkdir(parents=True)
    (folder / "worker-34ae30f668fb.json").write_text('{"key": "00", "pid": 120}', encoding="utf-8")
    (folder / "worker-broken.json").write_text("not json", encoding="utf-8")
    monkeypatch.setattr("backend.skills.discovery.appdata_dir", lambda: tmp_path)
    assert self_health._own_plugin_workers() == {120: "road-network"}
    known = {120: ("worker", ""), 121: ("worker", ""), 130: ("shared tool server", "C:/Ducky/UEFN-Ducky-Bridge.exe")}
    dt = self_health.ducky_footprint(procs, me, known, set(), now=10_000.0, last_used={})
    assert dt["parts"]["plugin_workers"] == 1161 and dt["parts"]["tool_servers"] == 220 and dt["parts"]["app"] == 236
    assert dt["plugin_workers"] == [{"pid": 120, "plugin": "road-network", "mb": 1161, "idle_min": None}]
    # it closes itself when idle: never reported as a leftover to stop
    findings = self_health._footprint_findings(dt, {})
    assert "plugin workers 1.13 GB" in findings[0]["what"] and not [f for f in findings if "unused" in f["what"]]
    # a key file left behind whose pid now belongs to something else changes nothing
    stale = self_health.ducky_footprint(procs, me, {130: known[130]}, set(), now=10_000.0, last_used={},
                                        own_workers={130: "road-network", 1: "road-network"})
    assert stale["parts"]["plugin_workers"] == 0 and stale["plugin_workers"] == []


def test_health_flags_turns_running_in_the_window():
    import threading

    threads = [threading.Thread(name="ca-stdout-abc12345"), threading.Thread(name="core-wait")]
    assert self_health.agents_in_window(threads, hosts_on=True) == ["abc12345"]
    assert self_health.agents_in_window(threads, hosts_on=False) == []
    snap = _base()
    snap["agents_in_window"] = ["abc12345"]
    found = [f for f in self_health.findings(snap) if "inside the window process" in f["what"]]
    assert len(found) == 1 and "abc12345" in found[0]["what"] and found[0]["severity"] == "medium"
    assert not [f for f in self_health.findings(_base()) if "inside the window process" in f["what"]]
