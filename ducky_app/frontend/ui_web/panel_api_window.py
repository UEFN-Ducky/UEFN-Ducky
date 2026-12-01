"""Window chrome, focus windows, browser panes, workspace dock. Mixin for PanelApi — methods stay on the PyWebView JS object."""

from __future__ import annotations

import sys
from typing import Any

import frontend.ui_web.panel_api as _pa


class PanelApiWindowMixin:
    def bind_tk_root(self, root: Any) -> None:
        self._tk_root = root
        from frontend.ui_web.window_spotlight import bind_root

        bind_root(root)

    def window_spotlight_replay(self, args: dict[str, Any] | None = None) -> dict[str, Any]:
        """Play a window Show me again from the chat button. Does not wait for Close."""
        from backend.tools.panel.panel_ui import show

        raw = dict(args or {})
        steps = raw.get("steps") if isinstance(raw.get("steps"), list) else None
        box = raw.get("box") if isinstance(raw.get("box"), dict) else None
        return show(
            target=str(raw.get("target") or ""),
            title=str(raw.get("title") or ""),
            body=str(raw.get("body") or ""),
            steps=steps,
            window=str(raw.get("window") or ""),
            box=box,
            click=raw.get("click") is True,
            wait=False,
        )

    def bind_window(self, window: Any, *, on_hide: Any, on_exit: Any) -> None:
        self._window = window
        self._hide_callback = on_hide
        self._exit_callback = on_exit
        from frontend.ui_web.agent_turns.push import set_panel_push

        set_panel_push(self._push)
        from frontend.ui_web.terminal import get_terminal_manager

        get_terminal_manager().set_push(self._push)
        self._flush_pending_panel_pushes()

    def _resolve_window(self) -> Any | None:
        try:
            import webview

            active = webview.active_window()
            if active is not None:
                return active
        except Exception:
            pass
        return self._window

    def _all_windows(self) -> list[Any]:
        try:
            from frontend.ui_web import focus_windows

            return focus_windows.all_windows()
        except Exception:
            return [self._window] if self._window else []

    def _evaluate_all(self, js: str) -> None:
        from frontend.ui_web.ui_dispatch import schedule_evaluate_js

        for w in self._all_windows():
            if w is None:
                continue
            schedule_evaluate_js(w, js)

    def get_window_bounds(self) -> dict[str, int | float]:
        w = self._resolve_window()
        if not w:
            return {"x": 0, "y": 0, "width": 920, "height": 640, "scale": 1.0}
        scale = 1.0
        if _pa.sys.platform == "win32":
            from frontend.ui_web.win_frameless import get_window_scale

            scale = get_window_scale(w)
        return {
            "x": int(w.x),
            "y": int(w.y),
            "width": int(w.width),
            "height": int(w.height),
            "scale": scale,
        }

    def set_window_bounds(self, x: int, y: int, width: int, height: int) -> None:
        w = self._resolve_window()
        if not w:
            return

        def apply() -> None:
            from frontend.ui_web import focus_windows
            from frontend.ui_web.window_layout import (
                MAIN_MIN_HEIGHT,
                MAIN_MIN_WIDTH,
                SIDEBAR_ONLY_MIN_WIDTH,
            )

            is_focus = focus_windows.is_focus_window(w)
            if is_focus:
                min_w, min_h = 360, SIDEBAR_ONLY_MIN_WIDTH
            elif self._sidebar_only_layout:
                min_w, min_h = SIDEBAR_ONLY_MIN_WIDTH, SIDEBAR_ONLY_MIN_WIDTH
            else:
                min_w, min_h = MAIN_MIN_WIDTH, MAIN_MIN_HEIGHT
            width_clamped = max(min_w, int(width))
            height_clamped = max(min_h, int(height))
            x_pos, y_pos = int(x), int(y)
            if _pa.sys.platform == "win32":
                from frontend.ui_web.win_frameless import set_window_bounds_hwnd

                if set_window_bounds_hwnd(w, x_pos, y_pos, width_clamped, height_clamped):
                    try:
                        w.x = x_pos
                        w.y = y_pos
                        w.width = width_clamped
                        w.height = height_clamped
                    except Exception:
                        pass
                    self._maximized = False
                    return
            w.move(x_pos, y_pos)
            w.resize(width_clamped, height_clamped)
            self._maximized = False

        native = getattr(w, "native", None)
        if native is not None and _pa.sys.platform == "win32":
            from frontend.ui_web.win_frameless import _run_on_form_ui

            _run_on_form_ui(native, apply)
        else:
            apply()

    def set_sidebar_only_layout(self, enabled: bool) -> None:
        """Toggle compact sidebar-only min size + native resize limits."""
        self._sidebar_only_layout = bool(enabled)
        w = self._resolve_window()
        if not w:
            return
        from frontend.ui_web.win_frameless import enter_sidebar_only_layout, exit_sidebar_only_layout

        if enabled:
            saved = enter_sidebar_only_layout(w)
            if saved:
                self._sidebar_only_saved_bounds = saved
        else:
            self._sidebar_only_saved_bounds = None
            exit_sidebar_only_layout(w)

    def get_sidebar_only_saved_bounds(self) -> dict[str, int | float] | None:
        return self._sidebar_only_saved_bounds

    def dock_focus_window_beside_main(self) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.dock_focus_window_beside_main()

    def uses_native_window_chrome(self) -> bool:
        return _pa.sys.platform == "win32"

    def begin_native_window_move(self) -> bool:
        w = self._resolve_window()
        if not w or _pa.sys.platform != "win32":
            return False
        from frontend.ui_web.win_frameless import begin_native_window_move

        return begin_native_window_move(w)

    def begin_native_window_resize(self, edge: str) -> bool:
        w = self._resolve_window()
        if not w or _pa.sys.platform != "win32":
            return False
        from frontend.ui_web.win_frameless import begin_native_window_resize

        return begin_native_window_resize(w, edge)

    def _read_maximized(self, w: Any) -> bool:
        """Prefer the real OS zoom state so native double-click maximise stays in sync."""
        if _pa.sys.platform == "win32":
            from frontend.ui_web.win_frameless import is_window_maximized

            return is_window_maximized(w)
        return self._maximized

    def is_window_maximized(self) -> bool:
        w = self._resolve_window()
        if not w:
            return False
        return self._read_maximized(w)

    def toggle_maximize(self) -> bool:
        w = self._resolve_window()
        if not w:
            return False
        # Decide from the actual window state, not a cached flag: the OS maximises the
        # window on a native caption double-click without routing through here, so a cached
        # bool drifts and the first button press becomes a wasted no-op.
        if self._read_maximized(w):
            w.restore()
            self._maximized = False
        else:
            w.maximize()
            self._maximized = True
        return self._read_maximized(w)

    def minimize_window(self) -> None:
        w = self._resolve_window()
        if w:
            w.minimize()

    def open_focus_window(self, focus_id: str, title: str, solo: bool = False) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.open_focus_window(focus_id, title, solo=bool(solo))

    def open_focus_window_group(self, tabs: list | None = None) -> None:
        """Move a batch of tabs into ONE focus window (sidebar-only hand-off)."""
        from frontend.ui_web import focus_windows

        focus_windows.open_focus_window_group(list(tabs or []))

    def list_focus_tab_ids(self) -> list[str]:
        """Tab ids currently hosted by any focus window."""
        from frontend.ui_web import focus_windows

        return focus_windows.list_focus_window_ids()

    def open_focus_window_at_point(self, focus_id: str, title: str, screen_x: int, screen_y: int) -> bool:
        """False when the drop landed back in the main window — caller keeps the tab."""
        from frontend.ui_web import focus_windows

        return focus_windows.open_focus_window_at_point(focus_id, title, int(screen_x), int(screen_y))

    def adopt_tab_into_this_focus_window(self, focus_id: str, title: str, wid: str = "") -> None:
        from frontend.ui_web import focus_windows

        # A drop target is not activated by the drag — the active window is the source.
        w = focus_windows.window_for_wid(str(wid or "")) or self._resolve_window()
        if w is None:
            raise RuntimeError("no window")
        focus_windows.adopt_tab_into_focus_window(focus_id, title, w)

    def raise_focus_window(self, focus_id: str) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.raise_focus_window(focus_id)

    def list_window_views(self) -> list[dict[str, Any]]:
        from frontend.window_view import list_window_views

        return list_window_views()

    def launch_uefn(self) -> dict[str, Any]:
        from frontend.window_view import launch_uefn

        return launch_uefn()

    def launch_uefn_project(self) -> dict[str, Any]:
        from frontend.window_view import launch_uefn_project

        return launch_uefn_project()

    def close_uefn(self) -> dict[str, Any]:
        from frontend.window_view import close_uefn

        return close_uefn()

    def restart_uefn_project(self) -> dict[str, Any]:
        from frontend.window_view import restart_uefn_project

        return restart_uefn_project()

    def rtc_signal(self, session_id: str, payload: object) -> bool:
        from frontend.ui_web.panel_httpd import rtc_signal

        return bool(rtc_signal(str(session_id or ""), payload))

    # ── Direct (tunnel-free) Remote View ────────────────────────────────

    def direct_rtc_answer(
        self, session: str, answer: object = None, fingerprint: str = "", error: str = ""
    ) -> bool:
        from frontend.remote_direct import resolve_answer

        return resolve_answer(
            str(session or ""), answer, error=str(error or ""), fingerprint=str(fingerprint or "")
        )

    def direct_rtc_connect(self, args: object = None) -> dict[str, Any]:
        """Loopback signaling for local end-to-end runs (same path the site mailbox uses)."""
        from frontend.remote_direct import rtc_connect

        return rtc_connect(args if isinstance(args, dict) else {})

    def remote_deny_methods(self) -> list[str]:
        """What a Remote View viewer may not call; it is never on this PC."""
        from frontend.duckyos_account import OFF_PC_DENY, REMOTE_DENY

        return sorted(REMOTE_DENY | OFF_PC_DENY)

    # ── Live editing: the main window hosts the spaces provider's peer connections ──

    def rtc_reply(self, request_id: str, result: object = None) -> bool:
        from backend.uefn_plugins import rtc

        return rtc.bridge().reply(str(request_id or ""), result)

    def rtc_event(self, peer: str, kind: str, payload: object = None) -> None:
        from backend.uefn_plugins import rtc

        rtc.bridge().event(str(peer or ""), str(kind or ""), payload)

    def window_input(self, hwnd: object, event: object) -> None:
        from frontend.window_view import handle_stream_message

        if isinstance(event, str):
            raw = event.encode("utf-8")
        else:
            raw = _pa.json.dumps(event if isinstance(event, dict) else {}).encode("utf-8")
        handle_stream_message(hwnd, raw)

    def window_box(self, hwnd: object) -> dict[str, Any]:
        from frontend.window_view import window_box

        return window_box(hwnd)

    def window_text_focus(self, hwnd: object) -> bool:
        from frontend.window_view import text_focus

        return bool(text_focus(hwnd))

    def capture_list_shield(self, on: bool = True) -> bool:
        """Our window titles blank while getDisplayMedia builds its window list."""
        from frontend.window_view import shield_capture_list

        return shield_capture_list(bool(on))

    def native_capture_start(self, view: object, fps: int = 30) -> dict[str, Any]:
        """Prompt-free capture of a window or display, any monitor (frames arrive as native-frame)."""
        from frontend.ui_web import native_capture_bridge

        try:
            return native_capture_bridge.start(str(view or ""), int(fps or 30))
        except Exception as exc:
            return {"ok": False, "error": str(exc)}

    def native_capture_stop(self, view: object) -> bool:
        from frontend.ui_web import native_capture_bridge

        return native_capture_bridge.stop(str(view or ""))

    # ── Browser panes (native WebView2 pinned inside a window; plugin web panes) ──

    def browser_pane_open(self, pane_id: str, url: str = "", wid: str = "") -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.open_pane(str(pane_id or ""), str(url or ""), str(wid or ""))

    def browser_pane_set_bounds(
        self,
        pane_id: str,
        x: float,
        y: float,
        width: float,
        height: float,
        viewport_w: float = 0.0,
        viewport_h: float = 0.0,
        visible: bool = True,
        why: str = "",
    ) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.set_bounds(
            str(pane_id or ""), float(x), float(y), float(width), float(height),
            float(viewport_w or 0.0), float(viewport_h or 0.0), bool(visible), str(why or ""),
        )

    def browser_pane_navigate(self, pane_id: str, url: str) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.navigate(str(pane_id or ""), str(url or ""))

    def browser_pane_command(self, pane_id: str, command: str) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.command(str(pane_id or ""), str(command or ""))

    def browser_pane_state(self, pane_id: str) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.get_state(str(pane_id or ""))

    def browser_pane_snapshot(self, pane_id: str) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.snapshot(str(pane_id or ""))

    def browser_pane_close(self, pane_id: str) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.close_pane(str(pane_id or ""))

    def browser_pane_list(self) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        panes = browser_overlay.list_panes()
        return {"ok": True, "panes": panes, "pane_count": len(panes)}

    def browser_clear_browsing_data(self, kinds: str = "all") -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.clear_browsing_data(str(kinds or "all"))

    def browser_runtime_info(self) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.runtime_info()

    def browser_site_security(self, pane_id: str = "") -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        # Must stay sync+fast: pywebview may invoke this on the UI thread.
        # Cookie waits are skipped on that thread inside site_security_info.
        return browser_overlay.site_security_info(str(pane_id or ""))

    def browser_pane_hide_all(self) -> dict[str, Any]:
        from frontend.ui_web import browser_overlay

        return browser_overlay.hide_all_panes()

    def report_open_tabs(self, window_id: str = "", tab_ids: list | None = None) -> None:
        from frontend.ui_web import tab_registry

        tab_registry.report_open_tabs(window_id or "main", list(tab_ids or []))

    def report_plugin_panel(self, window_id: str = "", tab_id: str = "", visible: bool = True, open: bool = True) -> None:  # noqa: A002
        """A plugin panel tab was shown, hidden or closed (agents are told when it is off screen;
        Live goes on: it is the whole team copy's, not a tab's)."""
        from backend.uefn_plugins.panel_presence import note_panel

        try:
            note_panel(window_id or "main", str(tab_id or ""), visible=bool(visible), open_=bool(open))
        except Exception:
            pass

    def focus_tab(self, tab_id: str, requesting_window: str = "") -> dict[str, object]:
        """VS Code single-tab rule: raise + activate the window that owns tab_id.

        Returns ok=False when no OTHER window owns it (caller opens locally + claims).
        """
        from frontend.ui_web import focus_windows, tab_registry

        owner = tab_registry.find_tab_owner(tab_id, exclude_window=requesting_window or "main")
        if not owner:
            return {"ok": False, "window_id": ""}
        try:
            if owner == "main":
                w = self._window
                if w is not None:
                    w.restore()
            else:
                # owner is an opaque wid (focus-<uuid>) — raise the OS window; the
                # tab itself activates via the tab_focus_request broadcast below.
                focus_windows.raise_window(owner)
        except Exception:
            pass
        self._push({"type": "tab_focus_request", "tab_id": tab_id, "window_id": owner})
        return {"ok": True, "window_id": owner}

    def claim_tab(self, tab_id: str, window_id: str = "") -> None:
        """Commit ownership, then tell other windows to close their copy."""
        from frontend.ui_web import tab_registry

        wid = window_id or "main"
        tab_registry.claim_tab(tab_id, wid)
        self._push({"type": "tab_claimed", "tab_id": tab_id, "window_id": wid})

    def get_tab_owner(self, tab_id: str) -> str:
        from frontend.ui_web import tab_registry

        return tab_registry.find_tab_owner(tab_id)

    def notify_focus_tab_active(self, focus_id: str, title: str) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.notify_focus_tab_active(focus_id, title)

    def report_focus_window_layout(self, birth_tab_id: str, layout: dict) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.report_focus_window_layout(birth_tab_id, layout if isinstance(layout, dict) else {})

    def return_tab_to_main(self, focus_id: str, title: str, wid: str = "") -> bool:
        from frontend.ui_web import focus_windows

        return bool(focus_windows.return_tab_to_main(focus_id, title, window_id=str(wid or "")))

    def close_focus_window(self, focus_id: str, reason: str = "", wid: str = "") -> None:
        from frontend.ui_web import focus_windows

        focus_windows.close_focus_window(focus_id, reason=str(reason or ""), window_id=str(wid or ""))

    def close_all_focus_windows(self) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.close_all_focus_windows()

    def get_editor_workspace(self, slug: str = "") -> dict[str, Any]:
        from frontend.ui_web.editor_workspace import load_editor_workspace

        return load_editor_workspace(slug.strip() or None)

    def save_editor_workspace(self, payload: dict[str, Any]) -> None:
        """Save the tabs, then tell every other page (the PC window, a phone) to reload them."""
        from frontend.ui_web.agent_turns.push import push_ui_event
        from frontend.ui_web.editor_workspace import save_editor_workspace

        data = dict(payload or {})
        origin = str(data.pop("origin", "") or "")
        save_editor_workspace(data)
        if origin:
            push_ui_event({"type": "editor_workspace_changed", "origin": origin})

    def get_workspace_dock(self, window_id: str = "main") -> dict[str, Any]:
        """Left/right rail layout (sides, widths, splits) — AppData durable store."""
        from frontend.ui_web.workspace_dock import load_window

        return load_window(window_id) or {}

    def save_workspace_dock(self, payload: dict[str, Any] | str | None) -> None:
        from frontend.ui_web.workspace_dock import save_window

        data = _pa._coerce_mapping(payload, label="workspace dock")
        window_id = str(data.get("window_id") or "main").strip() or "main"
        snapshot = data.get("snapshot")
        if not isinstance(snapshot, dict):
            snapshot = {k: v for k, v in data.items() if k != "window_id"}
        if not snapshot:
            return
        save_window(window_id, snapshot)

    def get_header_visibility(self) -> dict[str, Any]:
        from frontend.ui_web.workspace_dock import load_header

        return load_header()

    def save_header_visibility(self, payload: dict[str, Any] | str | None) -> None:
        from frontend.ui_web.workspace_dock import save_header

        data = _pa._coerce_mapping(payload, label="header visibility")

        def ids(key: str) -> list[str]:
            raw = data.get(key)
            return [str(x) for x in raw if str(x).strip()] if isinstance(raw, list) else []

        # applied: default-hidden buttons already hidden once, so turning one back on sticks.
        save_header({"hidden": ids("hidden"), "applied": ids("applied")})

    def restore_focus_windows(self, groups: list | None = None) -> None:
        from frontend.ui_web import focus_windows

        focus_windows.restore_groups(list(groups or []))

    def report_editor_state(self, relative_path: str, state: dict[str, Any]) -> None:
        from frontend.ui_web.verse_editor.editor_state_registry import report_state

        report_state(relative_path, state)

    def close_this_window(self, reason: str = "", wid: str = "", return_tabs: bool = False) -> None:
        from frontend.ui_web import focus_windows

        # The JS API is shared by every window, so "active window" is whichever
        # one has focus — not the caller. The caller's wid names it exactly.
        w = focus_windows.window_for_wid(str(wid or "")) or self._resolve_window()
        if w is None or w is self._window:
            return
        focus_windows.close_window(w, reason=str(reason or ""), return_tabs=bool(return_tabs))

    def is_focus_window(self) -> bool:
        from frontend.ui_web import focus_windows

        w = self._resolve_window()
        return w is not None and focus_windows.is_focus_window(w)

    def get_version(self) -> str:
        return _pa.__version__

    def get_app_update_status(self) -> dict[str, Any]:
        from frontend.version_check import get_app_update_status

        return get_app_update_status()

    def run_network_test(self) -> dict[str, Any]:
        """Settings → App Info "Test network": DNS, IPv4, IPv6, proxy and HTTPS to the site, and
        a secure connection to the storage host the update downloads come from."""
        from frontend.net_access import diagnose
        from frontend.version_check import update_base_url

        base = update_base_url()
        return diagnose(base + "/", download_url=base + "/api/v1/files/app-release/latest")

    def get_app_patch_notes(self) -> dict[str, Any]:
        from frontend.version_check import get_app_patch_notes

        return get_app_patch_notes()

    def get_auto_update_status(self) -> dict[str, Any]:
        from frontend.update_swap import status

        return status()

    def report_update_ui(self, state: dict[str, Any] | None = None) -> None:
        from frontend.update_swap import report_ui

        report_ui(state)

    def apply_auto_update_now(self) -> dict[str, Any]:
        from frontend.update_swap import apply_now

        return apply_now()

    def check_auto_update_now(self) -> dict[str, Any]:
        from frontend.update_swap import check_soon, status

        check_soon()
        return status()

    def get_whats_new(self) -> dict[str, Any]:
        from frontend.whats_new import get_whats_new

        return get_whats_new()

    def mark_whats_new_seen(self, version: str = "") -> dict[str, Any]:
        from frontend.whats_new import mark_whats_new_seen

        return mark_whats_new_seen(version)

    def get_install_info(self) -> dict[str, Any]:
        from frontend.install_info import get_install_info

        return get_install_info()

    def apply_update(self) -> dict[str, Any]:
        from frontend.updater import apply_update

        return apply_update()

    def get_update_progress(self) -> dict[str, Any]:
        from frontend.updater import get_update_progress

        return get_update_progress()

    def cancel_update(self) -> dict[str, Any]:
        from frontend.updater import cancel_update

        return cancel_update()

    def launch_uninstall(self) -> dict[str, Any]:
        from frontend.updater import launch_uninstall

        return launch_uninstall()

    def open_download_page(self) -> None:
        import webbrowser

        from frontend.version_check import download_page_url

        webbrowser.open(download_page_url())

    def native_menu_pick(self, token: str = "", command_id: int = -1) -> dict[str, Any]:
        """The Ducky-styled right-click menu over typed text answered: run WebView2's own
        command ``command_id`` (a spelling fix, Paste...) or nothing (-1)."""
        from frontend.ui_web.webview_native_menu import pick

        try:
            cid = int(command_id)
        except (TypeError, ValueError):
            cid = -1
        ok = pick(str(token or ""), cid)
        if not ok and cid >= 0:
            # Under Ducky-Launcher.exe the WebView2 (and its menu) is the launcher's.
            from frontend.native_host import launcher_windows

            send = launcher_windows.sender_of(getattr(self, "_window", None)) if launcher_windows.active() else None
            if send is not None:
                ok = launcher_windows.ask_menu(send, str(token or ""), [cid]) is not None
        return {"ok": ok}

    def open_devtools(self) -> dict[str, Any]:
        """Open WebView2 DevTools (Inspector) even in production builds."""
        w = self._resolve_window()
        if w is None:
            return {"ok": False, "error": "no window"}
        try:
            native = getattr(w, "native", None)
            browser = getattr(native, "browser", None) or getattr(native, "webview", None)
            # WinForms Edge: native.webview is the WebView2 control; CoreWebView2 on it.
            ctrl = getattr(native, "webview", None) or getattr(browser, "webview", None) or browser
            core = getattr(ctrl, "CoreWebView2", None)
            if core is None:
                return {"ok": False, "error": "CoreWebView2 unavailable"}
            settings = getattr(core, "Settings", None)
            if settings is not None:
                try:
                    settings.AreDevToolsEnabled = True
                    settings.AreDefaultContextMenusEnabled = True
                    settings.AreBrowserAcceleratorKeysEnabled = True
                except Exception:
                    pass
            core.OpenDevToolsWindow()
            return {"ok": True}
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "error": str(exc)}

    def report_ui_error(self, source: str = "ui", message: str = "") -> dict[str, Any]:
        """One line in Settings → Errors from the page (e.g. a chat that never loaded), so
        problems the UI only times out on still leave a trace. Scrubbed like every log."""
        import re

        src = re.sub(r"[^a-z0-9_-]", "", str(source or "ui").lower())[:32] or "ui"
        text = str(message or "").strip()[:1000]
        if text:
            _pa.record_error(src, text)
        return {"ok": bool(text)}

    def crash_reports(self) -> dict[str, Any]:
        """Crash reports kept on this PC, newest first, with the exact text each one sends."""
        from frontend import boot_report

        return {"reports": boot_report.list_reports()}

    def crash_report_send(self, report_id: str = "") -> dict[str, Any]:
        from frontend import boot_report

        ok = boot_report.send_report(str(report_id or ""), str(_pa.__version__))
        return {"ok": ok, **({} if ok else {"error": "Couldn't send the report. Check your connection and try again."})}

    def crash_report_delete(self, report_id: str = "") -> dict[str, Any]:
        from frontend import boot_report

        return {"ok": boot_report.delete_report(str(report_id or ""))}

    def cache_font(self, family: str = "") -> dict[str, Any]:
        """Download a Google font picked in Appearance once into AppData; the page then loads
        it from the local panel server (``href``) instead of the internet."""
        from frontend.ui_web.font_cache import cache_google_font

        return cache_google_font(str(family or ""))

    def report_ui_crash(self, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        """Append a UI ErrorBoundary crash to AppData for support / debugging."""

        data = payload if isinstance(payload, dict) else {}
        try:
            from backend.util.privacy import scrub
            from frontend.app_paths import resolve_app_data_dir

            path = resolve_app_data_dir(for_write=True) / "ui_crashes.jsonl"
            row = {
                "ts": _pa.time.time(),
                "version": _pa.__version__,
                "label": str(data.get("label") or ""),
                "message": scrub(str(data.get("message") or ""))[:2000],
                "stack": scrub(str(data.get("stack") or ""))[:8000],
                "componentStack": scrub(str(data.get("componentStack") or ""))[:8000],
                "appVersion": str(data.get("appVersion") or _pa.__version__),
                "pluginId": str(data.get("pluginId") or "")[:128],
                "surface": str(data.get("surface") or "")[:128],
                "faultKind": str(data.get("faultKind") or "")[:32],
                "faultAction": str(data.get("faultAction") or "")[:32],
            }
            try:
                from frontend import usage_stats

                usage_stats.ui_crash(row["faultKind"] or row["surface"] or row["label"] or "boundary")
            except Exception:
                pass
            from backend.store.switch import use_db

            if use_db("events"):
                from backend.store.repos import events as _ev

                _ev.insert("ui_crash", ts=row["ts"], source=row["surface"] or row["label"], message=row["message"], payload=row)
                return {"ok": True, "path": "ducky.db:events/ui_crash"}
            with open(path, "a", encoding="utf-8") as f:
                f.write(_pa.json.dumps(row, ensure_ascii=False) + "\n")
            return {"ok": True, "path": str(path)}
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "error": str(exc)}

    def open_external_url(self, url: str) -> None:
        """Open an https link in the user's default browser (settings help links)."""
        u = str(url or "").strip()
        if not u.startswith("https://"):
            return
        from frontend.ui_web.panel_httpd import remote_session_count

        if remote_session_count() > 0:
            self._push({"type": "open_url", "url": u})
            return
        import webbrowser

        webbrowser.open(u)

    def snip_screen(self, conv_id: str = "") -> dict[str, Any]:
        """Open the region snipper (Windows; Linux X11 or the Wayland portal; macOS screencapture)
        and attach the result to the chat.

        Accepted snips are saved in that chat's AppData attachments folder.
        Never Temp, tool_captures, or the UEFN project.
        """
        if _pa.sys.platform not in ("win32", "darwin") and not _pa.sys.platform.startswith("linux"):
            return {"ok": False, "reason": "unsupported"}
        from frontend.ui_web.snip_overlay import snip_screen_interactive

        result = snip_screen_interactive(self._tk_root)
        if result.get("ok") and result.get("data_base64"):
            try:
                import base64 as _b64
                from datetime import datetime

                from frontend.ui_web.conversation_attachments import save_chat_screenshot

                raw = _b64.b64decode(str(result["data_base64"]))
                name = f"snip-{datetime.now().strftime('%Y%m%d-%H%M%S-%f')[:-3]}.png"
                result["name"] = name
                saved = save_chat_screenshot(raw, prefix="snip", conv_id=str(conv_id or ""))
                if saved.get("ok") and saved.get("path"):
                    result["name"] = str(saved.get("filename") or name)
                    result["path"] = str(saved["path"])
                    result["capture_path"] = str(saved.get("capture_path") or saved["path"])
                    result["media_url"] = str(saved.get("media_url") or "")
            except Exception:
                pass  # disk copy is best-effort; the composer attachment still works
        return result

    def hide_window(self) -> None:
        if self._hide_callback:
            self._hide_callback()

    def consume_dropped_file_paths(self, names: list[str] | None = None) -> dict[str, Any]:
        """Real paths of files just dropped from Explorer onto a plugin panel.

        WebView2 hands pywebview the full path of every dropped file (``FilesDropped``
        with ``CoreWebView2File`` objects) for drops anywhere in the window, including
        plugin iframes, but only the top document's drop handler ever consumed them. A
        panel that received a DOM ``drop`` passes the file names it saw; the matching
        entries are returned once and removed, so a later drop elsewhere cannot reuse them.
        """
        from backend.automations.files import file_ref, kind_of, with_url

        wanted = [str(n) for n in (names or []) if isinstance(n, str) and n]
        try:
            from webview.dom import _dnd_state
        except Exception:
            return {"ok": True, "files": []}
        pending = list(_dnd_state.get("paths") or [])
        taken: list[str] = []
        remaining = []
        for entry in pending:
            try:
                base, full = entry
            except (TypeError, ValueError):
                continue
            if (not wanted or base in wanted) and full and full not in taken:
                taken.append(str(full))
            else:
                remaining.append(entry)
        _dnd_state["paths"] = remaining
        return {"ok": True, "files": [with_url(file_ref(path, kind_of(path))) for path in taken]}

    def pick_project_path(self) -> str | None:
        # Prefer pywebview's native dialog: it runs on the GUI thread and is safe to call from
        # this JS-API worker thread. The Tk route can't (Tk is owned by the pump thread, and
        # cross-thread ``root.after`` raises "main thread is not in main loop").
        win = self._window
        if win is not None:
            return self._pick_project_path_webview(win)
        return self._pick_project_path_standalone()

    def _pick_project_path_webview(self, win: Any) -> str | None:
        import webview

        try:
            folder_type = webview.FileDialog.FOLDER
        except AttributeError:  # older pywebview
            folder_type = getattr(webview, "FOLDER_DIALOG", 20)

        try:
            picked = win.create_file_dialog(folder_type)
            if picked:
                return _picked_project_root(str(picked[0]))
        except Exception:
            return None
        return None

    def _pick_project_path_dialog(self, root: Any) -> str | None:
        from tkinter import filedialog

        d = filedialog.askdirectory(title="Project folder", parent=root)
        if d:
            return _picked_project_root(d)
        return None

    def _pick_project_path_standalone(self) -> str | None:
        if sys.platform == "darwin":
            return None  # no Tk beside Cocoa; the window's dialog is the picker
        try:
            import tkinter as tk

            root = tk.Tk()
            root.withdraw()
            try:
                return self._pick_project_path_dialog(root)
            finally:
                root.destroy()
        except Exception:
            return None

    def open_appdata(self) -> None:
        d = _pa.default_app_data_dir()
        d.mkdir(parents=True, exist_ok=True)
        _pa.os.startfile(str(d))  # type: ignore[attr-defined]

    def appdata_overview(self) -> dict:
        from frontend.appdata_maintenance import appdata_overview

        return appdata_overview()

    def appdata_children(self, rel: str = "") -> dict:
        from frontend.appdata_maintenance import appdata_children

        return appdata_children(rel or "")

    def appdata_open(self, rel: str = "") -> None:
        from frontend.appdata_maintenance import resolve_appdata_rel

        path = resolve_appdata_rel(rel or "")
        if path is None:
            return
        if not (rel or "").strip():
            path.mkdir(parents=True, exist_ok=True)
        if not path.exists():
            return
        self.open_path_in_explorer(str(path))

    def appdata_clear(self, rel: str) -> dict:
        from frontend.appdata_maintenance import appdata_clear

        return appdata_clear(rel or "")

    def appdata_delete(self, rel: str) -> dict:
        from frontend.appdata_maintenance import appdata_delete

        return appdata_delete(rel or "")

    def appdata_sweep(self) -> dict:
        from frontend.appdata_maintenance import maintain_appdata

        return maintain_appdata()

    def appdata_projects(self) -> dict:
        from frontend.appdata_maintenance import appdata_projects

        return appdata_projects()

    def appdata_delete_project(self, slug: str) -> dict:
        from frontend.appdata_maintenance import delete_project_appdata

        removed = delete_project_appdata(slug or "")
        return {"ok": True, "removed": removed}

    def appdata_clear_caches(self) -> dict:
        from frontend.appdata_maintenance import appdata_clear_caches

        return appdata_clear_caches()

    # ADR 0003 — Settings → General → App Data → Database.
    def store_overview(self) -> dict:
        from frontend.store_admin import overview

        return overview()

    def store_table_preview(self, table: str, limit: int = 50, offset: int = 0) -> dict:
        from frontend.store_admin import table_preview

        return table_preview(table or "", limit, offset)

    def store_action(self, action: str, arg: str = "") -> dict:
        from frontend.store_admin import action as run_action

        return run_action(action or "", arg or "")

    # Skill and tool search index (backend/search): Database tab card, studio and picker boxes.
    def search_status(self) -> dict:
        from backend.search.indexer import status

        return status()

    def search_rebuild(self) -> dict:
        from backend.search.indexer import rebuild

        return rebuild()

    def search_query(self, text: str, kind: str = "skills", limit: int = 20) -> dict:
        """Ranked skills or tools for the app's own search boxes (every installed one)."""
        from backend.search import query
        from backend.store.repos import search as repo

        k = (kind or "skills").strip().lower()
        lim = max(1, min(int(limit or 20), 50))
        try:
            if k == "tools":
                names = repo.tool_names()
                rows = query.search(text or "", kinds=query.TOOL_KINDS, limit=lim,
                                    context=query.chat_context(allowed_tools=names))
            else:
                rows = query.search(text or "", limit=lim)
        except Exception as exc:  # noqa: BLE001 — the box falls back to plain filtering
            return {"ok": False, "error": f"{type(exc).__name__}: {exc}", "results": []}
        return {"ok": True, "results": rows}

    def _pick_save_file_webview(
        self,
        win: Any,
        *,
        default_name: str,
        file_types: tuple[str, ...],
    ) -> str | None:
        import webview

        try:
            save_type = webview.FileDialog.SAVE
        except AttributeError:
            save_type = getattr(webview, "SAVE_DIALOG", 30)
        try:
            picked = win.create_file_dialog(
                save_type,
                save_filename=default_name,
                file_types=file_types,
            )
            if picked:
                return str(picked if isinstance(picked, str) else picked[0])
        except ValueError:
            # Invalid file_types filter — retry with a safe fallback.
            try:
                picked = win.create_file_dialog(
                    save_type,
                    save_filename=default_name,
                    file_types=("All files (*.*)",),
                )
                if picked:
                    return str(picked if isinstance(picked, str) else picked[0])
            except Exception:
                return None
        except Exception:
            return None
        return None

    def _pick_open_file_webview(self, win: Any, *, file_types: tuple[str, ...]) -> str | None:
        import webview

        try:
            open_type = webview.FileDialog.OPEN
        except AttributeError:
            open_type = getattr(webview, "OPEN_DIALOG", 10)
        try:
            picked = win.create_file_dialog(open_type, file_types=file_types)
            if picked:
                return str(picked[0] if isinstance(picked, (list, tuple)) else picked)
        except ValueError:
            try:
                picked = win.create_file_dialog(open_type, file_types=("All files (*.*)",))
                if picked:
                    return str(picked[0] if isinstance(picked, (list, tuple)) else picked)
            except Exception:
                return None
        except Exception:
            return None
        return None

    def open_path_in_explorer(self, path: str) -> None:
        import subprocess

        target = _pa.Path(path).expanduser()
        if not target.exists():
            target = target.parent
        if not target.exists():
            return
        if target.is_file():
            subprocess.run(["explorer", "/select,", str(target)], check=False)
        else:
            _pa.os.startfile(str(target))  # type: ignore[attr-defined]

    def open_project_path_in_explorer(self, relative_path: str) -> None:
        from frontend.ui_web.project_files import resolve_project_file_path

        self.open_path_in_explorer(resolve_project_file_path(relative_path))

    def terminal_spawn(
        self,
        shell: str = "bash",
        cwd: str = "",
        title: str = "",
        push_open: bool = False,
        conv_id: str = "",
        reuse_idle: bool = False,
        activate: bool = True,
        from_agent: bool = False,
    ) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        workdir = _pa._normalize_project_path(cwd) if cwd.strip() else ""
        return get_terminal_manager().spawn(
            shell=shell, cwd=workdir or None, title=title, push_open=push_open, conv_id=conv_id,
            reuse_idle=reuse_idle, activate=activate, from_agent=from_agent,
        )

    def terminal_kill(self, session_id: str) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().kill(session_id.strip())

    def terminal_hold(self, session_id: str) -> dict[str, Any]:
        """A workflow run in another process (the tool server) keeps its terminal open."""
        from frontend.ui_web.terminal import get_terminal_manager

        get_terminal_manager().hold(session_id.strip())
        return {"ok": True}

    def terminal_let_go(self, session_id: str) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        get_terminal_manager().let_go(session_id.strip())
        return {"ok": True}

    def terminal_busy(self, session_id: str) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().busy_state(session_id.strip())

    def terminal_busy_many(self, session_ids: list[str]) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().busy_state_many(list(session_ids or []))

    def terminal_list(self) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return {"sessions": get_terminal_manager().list_sessions()}

    def terminal_resize(self, session_id: str, cols: int, rows: int) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().resize(session_id.strip(), cols, rows)

    def terminal_request_command(
        self,
        session_id: str,
        command: str,
        source: str = "",
        conv_id: str = "",
        agent_run: bool = False,
        wait: bool = True,
        background: bool = False,
        approval_timeout_s: float = 120.0,
        command_timeout_s: float = 300.0,
        auto_approve: bool = False,
        expect_minutes: float = 0.0,
        early_return: bool = True,
    ) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        mgr = get_terminal_manager()
        if agent_run:
            return mgr.run_agent_command(
                session_id.strip(), command, source=source, conv_id=conv_id,
                wait=wait, background=background, auto_approve=auto_approve,
                approval_timeout_s=approval_timeout_s, command_timeout_s=command_timeout_s,
                expect_minutes=expect_minutes, early_return=early_return,
            )
        return mgr.request_command(
            session_id.strip(), command, source=source, conv_id=conv_id,
        )

    def terminal_approve_command(self, request_id: str, scope: str = "once", answered_in: str = "") -> dict[str, Any]:
        """scope: once, always (this command in the chat that asked) or all (everything in it).
        answered_in: the chat whose card was used (a member's card also shows in its lead's chat)."""
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().approve_command(
            str(request_id or "").strip(), scope=str(scope or "once"), answered_in=str(answered_in or "").strip())

    def terminal_pending_commands(self) -> list[dict[str, Any]]:
        """Agent commands still waiting for an answer (a reloaded window shows their cards)."""
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().list_pending()

    def terminal_reject_command(self, request_id: str, reason: str = "") -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().reject_command(request_id.strip(), reason=reason or "rejected by user")

    def terminal_read_output(self, session_id: str, max_chars: int = 8000) -> dict[str, Any]:
        from frontend.ui_web.terminal import get_terminal_manager

        return get_terminal_manager().read_output(session_id.strip(), max_chars=max_chars)

    def exit_all(self) -> bool:
        from frontend.ui_web.shutdown import abort_and_quit

        holder = getattr(self, "_window_holder", None)
        if not isinstance(holder, dict):
            holder = {}
        abort_and_quit(api=self, tk_root=self._tk_root, window_holder=holder)
        return True


def _picked_project_root(picked: str) -> str:
    """Any folder is a project: an island (``*.uefnproject``) or a plain folder.

    A pick Ducky can't open (a whole drive, say) comes back as-is so
    ``inspect_project_folder`` / ``set_project_root`` can say why.
    """
    from frontend.project_kind import project_root_path

    try:
        return str(project_root_path(picked))
    except (OSError, ValueError):
        return picked
