"""Website and MCP group calls use the process's one PanelApi."""
from frontend.ui_web import panel_api


def _count_constructions(monkeypatch) -> list[object]:
    built: list[object] = []
    monkeypatch.setattr(panel_api.PanelApi, "__init__", lambda self: built.append(self))
    monkeypatch.setattr(panel_api, "_shared_api", None)
    return built


def test_website_rpc_and_mcp_group_tools_share_one_panel_api(monkeypatch):
    from backend.tools.panel import ducky_panel
    from frontend.duckyos_account import dispatch_desktop_rpc

    built = _count_constructions(monkeypatch)
    monkeypatch.setattr(panel_api.PanelApi, "list_folders", lambda self: [], raising=False)
    for _ in range(5):
        assert dispatch_desktop_rpc("list_folders", {}) == {"ok": True, "result": []}
    apis = {id(ducky_panel._panel_api()) for _ in range(5)}
    assert len(built) == 1
    assert apis == {id(built[0])}
