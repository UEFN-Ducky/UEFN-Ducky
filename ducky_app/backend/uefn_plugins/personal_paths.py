"""Moved to ``backend.uefn_plugins.plugin_host.personal_paths``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import personal_paths as _moved

sys.modules[__name__] = _moved
