"""A chat's edited files (``files/session_files.rs``, through ``/__rs/files/session_files``):
the per-message stats and the chat's counts match ``session_files.py``; and its file list."""

from __future__ import annotations


def _call(name: str, args: object, status: str = "success") -> dict:
    return {"type": "tool_call", "name": name, "arguments": args, "status": status}


_MESSAGES = [
    {"role": "user", "blocks": [_call("workspace_write_file", {"relative_path": "user.txt"})]},
    {"role": "assistant", "blocks": [
        {"type": "text", "text": "hi"},
        _call("workspace_write_file", {"relative_path": "Verse\\a.verse", "content": "a\nb\nc"}),
        _call("workspace_edit_file", {"relative_path": "  b.md  "}),
        _call("workspace_write_file", {"relative_path": "failed.txt"}, status="error"),
        _call("create_project_file", {"path": "c.txt", "content": "x\n"}),
        _call("create_project_verse_file", {"relative_path": "", "path": "d.verse", "content": ""}),
        _call("rename_project_entry", {"source_relative": "e.txt"}),
        _call("workspace_move_file", {"destination": "f/g.txt"}),
        _call("workspace_read_file", {"relative_path": "read.txt"}),
        _call("workspace_write_file", "not a dict"),
        "not a block",
    ]},
    {"role": "assistant", "blocks": [
        _call("move_project_entry", {"dest_parent_relative": "Verse/a.verse"}),
        _call("workspace_write_file", {"relative_path": "b.md", "content": "one\ntwo\n"}),
    ]},
    {"role": "assistant"},
]


def test_session_files_match_python(rust_store) -> None:
    from frontend.ui_web import session_files

    theirs = {
        "per": [[n, sorted(paths)] for n, paths in map(session_files.message_stats, _MESSAGES)],
        "stats": session_files.session_stats_from_messages(_MESSAGES),
        "files": [
            {"path": "Verse/a.verse", "kind": "move"},
            {"path": "b.md", "kind": "write", "lines_added": 2},
            {"path": "c.txt", "kind": "create", "lines_added": 1},
            {"path": "d.verse", "kind": "create"},
            {"path": "e.txt", "kind": "rename"},
            {"path": "f/g.txt", "kind": "move"},
        ],
    }
    status, ours = rust_store.request("/__rs/files/session_files", {"messages": _MESSAGES})
    assert status == 200, ours
    assert ours == theirs, f"\nrust   {ours}\npython {theirs}"
    assert theirs["stats"]["file_count"] == 6
