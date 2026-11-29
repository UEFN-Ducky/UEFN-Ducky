"""Moved to ``backend.uefn_plugins.plugin_host.model_gate`` (the Allowed models file is ported
to Rust, ``plugins/model_gate.rs``). This name is an alias of it, so the Settings picker's
``allowed_models`` / ``set_allowed_models`` still work."""
import sys

from backend.uefn_plugins.plugin_host import model_gate as _moved

sys.modules[__name__] = _moved
