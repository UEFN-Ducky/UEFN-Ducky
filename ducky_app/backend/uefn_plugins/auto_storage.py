"""Moved to ``backend.uefn_plugins.plugin_host.auto_storage`` (the sidecar method
``auto_storage_after_nested_tool`` serves the nested-MCP hook). This name is an alias of it,
so ``client_pool``'s ``after_nested_tool`` still works."""
import sys

from backend.uefn_plugins.plugin_host import auto_storage as _moved

sys.modules[__name__] = _moved
