"""Moved to ``backend.uefn_plugins.plugin_host.plugin_lint``. This name is an alias of it, so
old imports (tick_gate, panel_ai_plugins, scripts/check_findability.py) still work."""
import sys

from backend.uefn_plugins.plugin_host import plugin_lint as _moved

sys.modules[__name__] = _moved
