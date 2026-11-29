"""Moved to ``backend.uefn_plugins.plugin_host.compile``. This name is an alias of it, so old
imports, ``monkeypatch`` targets and ``python -m backend.uefn_plugins.compile`` still work."""
import sys

from backend.uefn_plugins.plugin_host import compile as _moved

if __name__ == "__main__":
    raise SystemExit(_moved.main())
sys.modules[__name__] = _moved
