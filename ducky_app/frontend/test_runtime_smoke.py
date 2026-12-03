"""--runtime-smoke boots the plugin host the way Ducky-Backend does and always writes its report."""

from __future__ import annotations

import json
import sys

from frontend import runtime_smoke


def test_report_is_written_even_when_the_smoke_fails(tmp_path, monkeypatch) -> None:
    from backend.uefn_plugins import plugin_host

    monkeypatch.setitem(sys.modules, "backend.uefn_plugins.plugin_host.sidecar", None)  # its import now raises
    # An earlier test in this worker may have imported it: `from pkg import x` reads the attribute first.
    monkeypatch.delattr(plugin_host, "sidecar", raising=False)
    out = tmp_path / "smoke.json"
    assert runtime_smoke.run(str(out)) == 1
    report = json.loads(out.read_text(encoding="utf-8"))
    assert report["ok"] is False and "plugin_host" not in report and report["error"]


def test_smoke_reports_the_plugin_host(tmp_path, monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import boot, sidecar

    ops = {"hello": lambda _a: {"protocol": sidecar.PROTOCOL}, "list_tools": lambda _a: [{"name": "a"}, {"name": "b"}],
           "status": lambda _a: {"loaded": True}}
    monkeypatch.setattr(sidecar, "handlers", lambda only, skip: ops)
    monkeypatch.setattr(boot, "ensure_plugins_loaded", lambda timeout: True)
    out = tmp_path / "smoke.json"
    assert runtime_smoke.run(str(out)) == 0
    report = json.loads(out.read_text(encoding="utf-8"))
    assert report["ok"] is True and report["tls"]["truststore"]
    assert report["plugin_host"] == {"protocol": sidecar.PROTOCOL, "status": {"loaded": True}, "tools": 2}
