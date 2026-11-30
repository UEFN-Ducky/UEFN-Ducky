"""Moved to ``backend.uefn_plugins.plugin_host.store_manifest``. This name is an alias of it."""
import sys

from backend.uefn_plugins.plugin_host import store_manifest as _moved

sys.modules[__name__] = _moved
