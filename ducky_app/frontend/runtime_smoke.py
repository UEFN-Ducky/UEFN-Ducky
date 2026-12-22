"""``UEFN-Ducky.exe --runtime-smoke <out.json>``: the frozen app's one job is the plugin host,
so boot it headlessly the way ``Ducky-Backend`` does (``plugins/sidecar.rs``): hello, load the
installed plugins, list their tools. Uses no user configuration beyond what is installed."""
from __future__ import annotations

import json
import platform
from pathlib import Path

LOAD_TIMEOUT_S = 120.0


def run(output: str) -> int:
    report: dict = {"ok": False, "python": platform.python_version()}
    try:
        _run(report)
        report["ok"] = True
        return 0
    except Exception as exc:
        report["error"] = f"{type(exc).__name__}: {exc}"
        return 1
    finally:
        Path(output).write_text(json.dumps(report, indent=2), encoding="utf-8")


def _run(report: dict) -> None:
    # An EXE without truststore checks HTTPS with OpenSSL alone: "certificate has expired"
    # on PCs missing a newer root (plugin downloads). Never ship that.
    import truststore

    from frontend.ssl_boot import https_context

    assert isinstance(https_context(), truststore.SSLContext), "HTTPS is not verified by the OS store"
    report["tls"] = {"truststore": truststore.__version__}

    # The picture library plugins import as PIL: its native half is a file of its own.
    from io import BytesIO

    from PIL import Image, _native

    small = BytesIO()
    Image.new("RGBA", (64, 64), "#ff8800").resize((8, 8), Image.Resampling.LANCZOS).save(small, "PNG")
    assert Image.open(small).getpixel((4, 4)) == (255, 136, 0, 255), "the picture library reads back another color"
    report["pictures"] = _native.lib_path().name

    from backend.uefn_plugins.plugin_host import sidecar
    from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded

    ops = sidecar.handlers(set(), set())
    hello = ops["hello"]({})
    assert hello.get("protocol") == sidecar.PROTOCOL, hello
    assert ensure_plugins_loaded(timeout=LOAD_TIMEOUT_S), f"plugins did not load in {LOAD_TIMEOUT_S:.0f} s"
    tools = ops["list_tools"]({})
    report["plugin_host"] = {"protocol": hello["protocol"], "status": ops["status"]({}), "tools": len(tools)}
