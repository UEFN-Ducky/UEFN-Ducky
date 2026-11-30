"""Moved to ``backend.uefn_plugins.plugin_host.chat_view``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import chat_view as _moved

sys.modules[__name__] = _moved
