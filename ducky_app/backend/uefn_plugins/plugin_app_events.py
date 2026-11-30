"""Moved to ``backend.uefn_plugins.plugin_host.plugin_app_events``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import plugin_app_events as _moved

sys.modules[__name__] = _moved
