"""Desktop Workflows: graphs owned by Local or a shared space, runner, plugin nodes, panel-process scheduler.

Importing this package imports none of its modules: the names below load on first use. Its
``__init__`` used to import ``.store``, so a thread importing ``backend.automations.store``
directly (the plugin load) and one importing the package (the first picture's ``.media``) took
the two module locks in opposite orders. Dec 10 2026: the first picture on a fresh plugin host
failed "deadlock detected by _ModuleLock('backend.automations.store')".
"""

import importlib

_NAMES = {
    "copy_workflow": ("backend.automations.store", "copy_workflow"),
    "delete_workflow": ("backend.automations.store", "delete_workflow"),
    "emit_trigger": ("backend.automations.runner", "emit_trigger"),
    "get_workflow": ("backend.automations.store", "get_workflow"),
    "list_workflow_nodes": ("backend.automations.catalog", "list_nodes"),
    "list_workflows": ("backend.automations.store", "list_workflows"),
    "run_workflow": ("backend.automations.runner", "run_workflow"),
    "save_workflow": ("backend.automations.store", "save_workflow"),
}

__all__ = sorted(_NAMES)


def __getattr__(name: str):
    if name not in _NAMES:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    module, attr = _NAMES[name]
    return getattr(importlib.import_module(module), attr)
