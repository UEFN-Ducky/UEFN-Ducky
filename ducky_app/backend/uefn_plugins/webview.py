"""Moved to ``backend.uefn_plugins.plugin_host.webview``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import webview as _moved

sys.modules[__name__] = _moved
