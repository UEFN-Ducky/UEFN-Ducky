"""Moved to ``backend.uefn_plugins.plugin_host.asset_packs``. This name is an alias of it, so
the Store's install (``store.py``) still works."""
import sys

from backend.uefn_plugins.plugin_host import asset_packs as _moved

sys.modules[__name__] = _moved
