"""Moved to ``backend.uefn_plugins.plugin_host.cpu_check``. This name is an alias of it, so the
release workflows' ``from backend.uefn_plugins.cpu_check import ...`` still works."""
import sys

from backend.uefn_plugins.plugin_host import cpu_check as _moved

sys.modules[__name__] = _moved
