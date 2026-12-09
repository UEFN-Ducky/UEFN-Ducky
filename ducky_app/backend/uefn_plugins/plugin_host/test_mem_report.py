"""``--runtime-smoke --mem-report`` prints one private-MB row per load, then the total."""

from __future__ import annotations

import io
import sys

import pytest

from backend.uefn_plugins.plugin_host import mem_report


@pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API")
def test_the_report_lists_the_host_imports_and_the_total() -> None:
    out = io.StringIO()
    assert mem_report.run(out) == 0
    lines = out.getvalue().splitlines()
    assert any(line.endswith("(host imports)") for line in lines)
    assert lines[-1].endswith("total private")
