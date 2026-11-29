"""Moved to ``backend.uefn_plugins.plugin_host.one_module``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import one_module as _moved

sys.modules[__name__] = _moved
