"""Moved to ``backend.uefn_plugins.plugin_host.release_platforms``. This name is an alias of it,
so ``python -m backend.uefn_plugins.release_platforms`` and old imports still work."""
import sys

from backend.uefn_plugins.plugin_host import release_platforms as _moved

if __name__ == "__main__":
    raise SystemExit(_moved.main())
sys.modules[__name__] = _moved
