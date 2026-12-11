"""The dev-package check that stops the parity run when the pins differ (dev_pins.py)."""

from __future__ import annotations

from importlib import metadata

from . import dev_pins


def test_each_pin_this_python_lacks_is_named(tmp_path) -> None:
    requirements = tmp_path / "requirements-dev.txt"
    requirements.write_text("-r requirements.txt\n# why\npytest==9.0.3\npydantic==2.13.3  # recorded\n"
                            "tiktoken==0.13.0\nruff>=0.6\n", encoding="utf-8")
    installed = {"pytest": "9.0.3", "pydantic": "2.14.2", "ruff": "0.7.0"}

    def version_of(name: str) -> str:
        if name not in installed:
            raise metadata.PackageNotFoundError(name)
        return installed[name]

    assert dev_pins.pins_differ(requirements, version_of) == ["pydantic 2.14.2 (wants 2.13.3)", "tiktoken missing (wants 0.13.0)"]
    installed.update(pydantic="2.13.3", tiktoken="0.13.0")
    assert dev_pins.pins_differ(requirements, version_of) == []


def test_this_python_has_the_pins() -> None:
    assert dev_pins.pins_differ() == [] and dev_pins.tiktoken_problem() == ""
