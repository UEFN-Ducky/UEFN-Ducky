"""Groups made, found and joined: ``group_create``, ``group_find_or_create`` and
``group_add_member`` answer alike, refusals included. Each backend works on its own
fresh team and group names (``_each``), so neither finds the other's groups."""

from __future__ import annotations

import pytest

from .test_teams import _each, _seed, team  # noqa: F401  (team: the fixture)


def test_a_group_is_made_and_found_again_the_same(team, python, rust_store) -> None:
    def run(backend, tag):
        made = backend.call("group_create", f"Made {tag}", "", False)
        group = made[1].get("result") or {}
        hub = group.get("id", "")
        return [
            made,
            backend.call("group_create", f"  Inner {tag}  ", group.get("folder_id", ""), False),  # nested
            backend.call("group_find_or_create", f"Found {tag}"),  # none yet: made
            backend.call("group_find_or_create", f"Found {tag}"),  # reused
            backend.call("group_find_or_create", f"Made {tag}", "", False),  # the first one
            backend.call("group_members", hub),
        ]

    _each(python, rust_store, run)


@pytest.mark.xfail(strict=False, reason=(
    "Python bug: group_add_member lists a joined chat twice (its folder sync adds the row, "
    "then sync_moves adds it again with the next palette colour); Rust lists it once"
))
def test_chats_join_a_group_and_refusals_say_why(team, python, rust_store) -> None:
    def run(backend, tag):
        ids = _seed(tag, folder=True)
        hub, m1, out = ids["hub"], ids["m1"], ids["out"]
        return [
            backend.call("group_add_member", hub, out),
            backend.call("group_add_member", hub, out, True),  # now it leads
            backend.call("group_add_member", hub, m1, False, False),
            backend.call("group_add_member", hub, hub),  # a hub is no leaf
            backend.call("group_add_member", hub, "ghost"),
            backend.call("group_add_member", m1, out),  # not a group
            backend.call("group_add_member", "nope", out),
            backend.call("group_members", hub),
        ]

    _each(python, rust_store, run)
