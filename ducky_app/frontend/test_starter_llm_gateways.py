"""First-run popular plugin bundle — once, never auto-downloaded for existing installs."""

from __future__ import annotations

import errno
import json
import urllib.error
from pathlib import Path

import pytest

from frontend.starter_llm_gateways import (
    POPULAR_PLUGIN_SLUGS,
    ensure_starter_llm_gateways,
    starter_llm_onboard_pending,
    starter_setup_status,
)


@pytest.fixture
def isolated_appdata(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("APPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_STORE_BACKEND", "files")
    monkeypatch.delenv("UEFN_DUCKY_PROJECT_ROOT", raising=False)
    return tmp_path


def _write_plugin(root: Path, plugin_id: str, contributes: dict | None = None) -> None:
    folder = root / "UEFN-Ducky" / "uefn_plugins" / plugin_id
    folder.mkdir(parents=True, exist_ok=True)
    payload: dict = {
        "id": plugin_id,
        "kind": "plugin",
        "version": "1.0.0",
        "label": plugin_id,
        "default_enabled": True,
    }
    if contributes:
        payload["contributes"] = contributes
    (folder / "plugin.json").write_text(json.dumps(payload), encoding="utf-8")


def test_existing_plugin_install_is_grandfathered(isolated_appdata, monkeypatch) -> None:
    _write_plugin(isolated_appdata, "uefn")
    calls: list[str] = []

    def _boom(slug: str, **_kwargs):
        calls.append(slug)
        raise AssertionError("must not download for existing installs")

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _boom)
    peek = starter_llm_onboard_pending()
    assert peek["pending"] is False
    assert peek.get("grandfathered") is True
    out = ensure_starter_llm_gateways()
    assert out["first_run"] is False
    assert calls == []


def test_first_run_downloads_popular_bundle_once(isolated_appdata, monkeypatch) -> None:
    downloaded: list[str] = []

    def _fake_download(slug: str, **_kwargs):
        downloaded.append(slug)
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    peek = starter_llm_onboard_pending()
    assert peek["pending"] is True
    first = ensure_starter_llm_gateways()
    assert first["first_run"] is True
    assert first["installed"] == list(POPULAR_PLUGIN_SLUGS)
    assert first["errors"] == []
    second = ensure_starter_llm_gateways()
    assert second["first_run"] is False
    assert downloaded == list(POPULAR_PLUGIN_SLUGS)


def test_setup_installs_only_the_ticked_plugins(isolated_appdata, monkeypatch) -> None:
    """Setup page 2 sends the ticked slugs: only those download (bundle order), none = nothing."""
    from frontend.ui_web.panel_api_store import PanelApiStoreMixin

    downloaded: list[str] = []

    def _fake_download(slug: str, **_kwargs):
        downloaded.append(slug)
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    app = PanelApiStoreMixin.__new__(PanelApiStoreMixin)
    app._push_panel = lambda _event: None  # type: ignore[attr-defined]
    picked = [POPULAR_PLUGIN_SLUGS[2], POPULAR_PLUGIN_SLUGS[0], "not-in-the-bundle"]
    out = app.ensure_starter_llm_gateways(True, picked)
    assert downloaded == [POPULAR_PLUGIN_SLUGS[0], POPULAR_PLUGIN_SLUGS[2]]
    assert out["installed"] == downloaded and out["errors"] == []
    assert app.ensure_starter_llm_gateways(True, [])["installed"] == []
    assert downloaded == [POPULAR_PLUGIN_SLUGS[0], POPULAR_PLUGIN_SLUGS[2]]


def test_already_present_gateway_is_skipped(isolated_appdata, monkeypatch) -> None:
    _write_plugin(isolated_appdata, "anthropic")
    downloaded: list[str] = []

    def _fake_download(slug: str, **_kwargs):
        downloaded.append(slug)
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    peek = starter_llm_onboard_pending()
    assert peek["pending"] is True
    out = ensure_starter_llm_gateways()
    assert out["skipped"] == ["anthropic"]
    assert downloaded == [slug for slug in POPULAR_PLUGIN_SLUGS if slug != "anthropic"]


def test_force_downloads_when_grandfathered(isolated_appdata, monkeypatch) -> None:
    _write_plugin(isolated_appdata, "uefn")
    downloaded: list[str] = []

    def _fake_download(slug: str, **_kwargs):
        downloaded.append(slug)
        contributes = {"llm.providers": [{"id": slug}]} if slug == "openai" else None
        _write_plugin(isolated_appdata, slug, contributes)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    assert starter_llm_onboard_pending()["grandfathered"] is True
    blocked = ensure_starter_llm_gateways()
    assert blocked["first_run"] is False
    assert downloaded == []
    forced = ensure_starter_llm_gateways(force=True)
    assert forced["installed"] == [slug for slug in POPULAR_PLUGIN_SLUGS if slug != "uefn"]
    assert "uefn" in forced["skipped"]


def test_setup_status_detects_gateway_contrib(isolated_appdata) -> None:
    _write_plugin(isolated_appdata, "uefn")
    none = starter_setup_status()
    assert none["gateway_ids"] == []
    assert none["pending_first_run"] is False

    _write_plugin(
        isolated_appdata,
        "openai",
        {"llm.providers": [{"id": "openai", "label": "OpenAI"}]},
    )
    hit = starter_setup_status()
    assert hit["gateway_ids"] == ["openai"]
    assert hit["pending_first_run"] is False


def test_setup_status_lists_the_bundle_with_what_is_installed(isolated_appdata) -> None:
    _write_plugin(isolated_appdata, "openai")
    _write_plugin(isolated_appdata, "uefn")
    plugins = starter_setup_status()["plugins"]
    assert [p["slug"] for p in plugins] == list(POPULAR_PLUGIN_SLUGS)
    by_slug = {p["slug"]: p for p in plugins}
    assert by_slug["openai"] == {"slug": "openai", "label": "OpenAI", "group": "ai", "installed": True}
    assert by_slug["anthropic"]["installed"] is False and by_slug["google"]["group"] == "ai"
    assert by_slug["uefn"]["group"] == "uefn" and by_slug["uefn"]["installed"] is True
    assert by_slug["uefn"]["label"] == "UEFN" and "leveldesign" not in by_slug
    assert by_slug["playtester"]["group"] == "uefn" and by_slug["typesafe"]["group"] == "uefn"
    assert by_slug["uefn-asset-viewer"] == {"slug": "uefn-asset-viewer", "label": "UEFN Asset Viewer", "group": "uefn", "installed": False}
    assert {s for s, p in by_slug.items() if p["group"] == "create"} == {"blender", "meshy", "tripo", "adobe", "island-media-kit"}
    assert by_slug["piper"]["group"] == "extras" and by_slug["piper"]["label"] == "Pipe voices"
    # New users always get the in-app browser and the in-game play tester.
    assert by_slug["browser"]["group"] == "extras" and by_slug["browser"]["label"] == "Web Browser"
    assert by_slug["playtester"]["label"] == "Play Tester"
    # The account (Ducky AI) and the gateways install first, so Connect AI can start while the rest land.
    assert [p["slug"] for p in plugins][:5] == ["account", "anthropic", "openai", "google", "cursor"]
    assert {p["group"] for p in plugins[:5]} == {"ai"} and by_slug["account"]["label"] == "Ducky Account"
    # New users get Ducky Auto right after the gateways it routes between.
    assert plugins[5] == {"slug": "ducky-auto", "label": "Ducky Auto", "group": "ai", "installed": False}


def test_setup_turns_on_a_plugin_that_ships_off(isolated_appdata, monkeypatch) -> None:
    turned_on: list[str] = []

    def _fake_download(slug: str, **_kwargs):
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug, "enabled": slug != "piper"}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    monkeypatch.setattr(
        "backend.uefn_plugins.store.set_uefn_plugin_enabled",
        lambda slug, enabled, **_kw: turned_on.append(slug) or {"ok": True},
    )
    out = ensure_starter_llm_gateways()
    assert "piper" in out["installed"]
    assert turned_on == ["piper"]


def _account_error(message: str, code: str, cause: BaseException | None = None) -> Exception:
    from frontend.duckyos_account import DuckyOSAccountError

    err = DuckyOSAccountError(message, code=code)
    err.__cause__ = cause
    return err


_SECRET = "C:/Users/someone/AppData secret-detail"


@pytest.mark.parametrize(
    ("failure", "word", "kind"),
    [
        (lambda: _account_error(f"Network error: {_SECRET}", "network"), "offline", "offline"),
        (lambda: _account_error("uefnducky.org is busy (HTTP 429). Try again in a minute.", "store_error"),
         "store_busy", "busy"),
        (lambda: _account_error("Ducky Store plugin is not active on this tenant yet.", "store_unavailable"),
         "store_busy", "busy"),
        (lambda: _account_error("Downloaded zip failed hash check", "store_hash_mismatch"), "damaged", "other"),
        (lambda: OSError(errno.ENOSPC, f"No space left on device: {_SECRET}"), "disk_full", "other"),
        (lambda: _account_error("uefnducky.org refused the request (HTTP 403).", "store_error"), "http_403", "auth"),
        (lambda: _account_error("Store download failed", "store_download",
                                urllib.error.HTTPError("https://x", 502, "Bad Gateway", None, None)),
         "http_502", "server_error"),
        (lambda: {"ok": False, "error": f"plugin.json is invalid: {_SECRET}"}, "damaged", "other"),
        (lambda: {"ok": False, "error": "[WinError 112] There is not enough space on the disk"}, "disk_full", "other"),
        (lambda: RuntimeError(_SECRET), "other", "other"),
    ],
)
def test_setup_plugin_failure_sends_its_reason(isolated_appdata, monkeypatch, failure, word, kind) -> None:
    """Each failed setup plugin still counts as ok=False and also sends one error.code word."""
    from frontend import usage_stats

    sent: list[tuple[str, dict]] = []
    monkeypatch.setattr(usage_stats, "track", lambda name, **props: sent.append((name, props)))

    def _fake_download(slug: str, **_kwargs):
        made = failure()
        if isinstance(made, dict):
            return made
        raise made

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    slug = POPULAR_PLUGIN_SLUGS[0]
    out = ensure_starter_llm_gateways(force=True, slugs=[slug])
    assert [e["slug"] for e in out["errors"]] == [slug]
    assert sent[0] == ("setup.plugin", {"plugin_id": slug, "ok": False})
    name, props = sent[1]
    assert name == "error.code" and len(sent) == 2
    assert props["code"] == f"setup_plugin.{word}"
    assert props["where"] == "store" and props["kind"] == kind
    assert all("secret" not in str(v) and "space" not in str(v) for v in props.values())


def test_a_plugin_the_store_no_longer_has_is_left_out_without_an_error(isolated_appdata, monkeypatch) -> None:
    from frontend import usage_stats
    from frontend.starter_llm_gateways import ensure_popular_plugins

    sent: list[tuple[str, dict]] = []
    monkeypatch.setattr(usage_stats, "track", lambda name, **props: sent.append((name, props)))
    gone, there = POPULAR_PLUGIN_SLUGS[:2]

    def _fake_download(slug: str, **_kwargs):
        if slug == gone:
            raise _account_error("item not found", "store_error")
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    seen: list[tuple[str, str]] = []
    out = ensure_popular_plugins(force=True, slugs=[gone, there],
                                 on_progress=lambda e: seen.append((e["slug"], e["setup_phase"])))
    assert out["ok"] is True and out["errors"] == [] and out["installed"] == [there]
    assert seen == [(gone, "installing"), (gone, "unlisted"), (there, "installing"), (there, "installed")]
    assert sent == [("setup.plugin", {"plugin_id": there, "ok": True})]


def test_setup_plugin_success_sends_no_error_code(isolated_appdata, monkeypatch) -> None:
    from frontend import usage_stats

    sent: list[tuple[str, dict]] = []
    monkeypatch.setattr(usage_stats, "track", lambda name, **props: sent.append((name, props)))

    def _fake_download(slug: str, **_kwargs):
        _write_plugin(isolated_appdata, slug)
        return {"ok": True, "kind": "plugin", "id": slug}

    monkeypatch.setattr("frontend.duckyos_account.store_download_and_install", _fake_download)
    slug = POPULAR_PLUGIN_SLUGS[0]
    ensure_starter_llm_gateways(force=True, slugs=[slug])
    assert sent == [("setup.plugin", {"plugin_id": slug, "ok": True})]
