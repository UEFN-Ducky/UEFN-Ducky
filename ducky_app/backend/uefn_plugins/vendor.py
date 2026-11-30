"""Moved to ``backend.uefn_plugins.plugin_host.vendor``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import vendor as _moved

sys.modules[__name__] = _moved
