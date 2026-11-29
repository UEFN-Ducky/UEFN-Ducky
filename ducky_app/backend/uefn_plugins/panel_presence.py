"""Moved to ``backend.uefn_plugins.plugin_host.panel_presence`` (its state is ported to Rust,
``plugins/panel_presence.rs``). This name is an alias of it, so the window's ``note_panel``,
``forget_all`` at start and the Store's ``erase_plugin_local`` still work."""
import sys

from backend.uefn_plugins.plugin_host import panel_presence as _moved

sys.modules[__name__] = _moved
