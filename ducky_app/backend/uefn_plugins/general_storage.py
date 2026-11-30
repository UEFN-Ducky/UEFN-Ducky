"""Moved to ``backend.uefn_plugins.plugin_host.general_storage``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import general_storage as _moved

sys.modules[__name__] = _moved
