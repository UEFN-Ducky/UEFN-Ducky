"""The Browser tab's native panes by platform: Cocoa on macOS, GTK on Linux, and on Windows the
launcher's own (a process that hosts none asks the launcher). ``browser_overlay`` imports this as
its last line; importing a panes module rebinds its pane functions (``install``).
Plain imports, so PyInstaller bundles them (1.2.530 loaded them by a string name and died at start)."""

import sys

if sys.platform == "darwin":
    from frontend.native_host import cocoa_panes  # noqa: F401
elif sys.platform.startswith("linux"):
    from frontend.native_host import gtk_panes  # noqa: F401
elif sys.platform == "win32":
    from frontend.native_host import launcher_panes  # noqa: F401
