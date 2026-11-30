"""Moved to ``backend.uefn_plugins.plugin_host.data_shape``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import data_shape as _moved

sys.modules[__name__] = _moved
