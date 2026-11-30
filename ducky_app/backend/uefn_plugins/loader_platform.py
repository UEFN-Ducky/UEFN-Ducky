"""Moved to ``backend.uefn_plugins.plugin_host.loader_platform``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import loader_platform as _moved

sys.modules[__name__] = _moved
