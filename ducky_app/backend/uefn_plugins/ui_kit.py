"""Moved to ``backend.uefn_plugins.plugin_host.ui_kit``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import ui_kit as _moved

sys.modules[__name__] = _moved
