"""``folders``: the sidebar's chat folders, per account and project (see :mod:`.chats`, which
offers these functions under its own name)."""

from __future__ import annotations

from typing import Any

from backend.store import account_rows, db

DELETED_FOLDER_KEY = "deleted_folder:"


def _folder(row, account: str) -> dict[str, Any]:
    out = dict(row)
    out["name"] = account_rows.open_cached(str(out.get("name") or ""), account)
    return out


def folders_get(project_id: str) -> list[dict[str, Any]]:
    account = account_rows.current()
    rows = db.connect().execute(
        "SELECT id, name, parent_id, sort_order, group_hub_id FROM folders WHERE account_id=? AND project_id=? "
        "ORDER BY parent_id, sort_order, id",
        (account, project_id),
    ).fetchall()
    return [_folder(r, account) for r in rows]


def folders_list_all_projects() -> list[tuple[str, list[dict[str, Any]]]]:
    account = account_rows.current()
    rows = db.connect().execute(
        "SELECT project_id, id, name, parent_id, sort_order, group_hub_id FROM folders WHERE account_id=? "
        "ORDER BY project_id, parent_id, sort_order, id",
        (account,),
    ).fetchall()
    by: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        by.setdefault(str(r["project_id"]), []).append(_folder(r, account))
    return list(by.items())


def folder_project_id(folder_id: str) -> str | None:
    """The project a folder is stored under (the Archive folder is in every project: None)."""
    if not folder_id or folder_id == "archive":
        return None
    row = db.connect().execute(
        "SELECT project_id FROM folders WHERE account_id=? AND id=? LIMIT 1", (account_rows.current(), folder_id)
    ).fetchone()
    return str(row[0]) if row else None


def folders_replace(project_id: str, folders: list[dict[str, Any]]) -> None:
    account = account_rows.current()
    account_rows.ready(account)
    rows = [
        (
            account,
            project_id,
            str(f.get("id", "")),
            account_rows.seal(str(f.get("name", "")), account),
            str(f.get("parent_id", "") or ""),
            float(f.get("sort_order", 0.0) or 0.0),
            str(f.get("group_hub_id", "") or ""),
        )
        for f in folders
        if f.get("id")
    ]
    conn = db.connect()
    with db.write_txn(conn):
        # A writer holding a folder list read before a delete must not put the folder back.
        gone = {
            str(r[0])[len(DELETED_FOLDER_KEY):]
            for r in conn.execute(
                "SELECT key FROM workspace_state WHERE key >= ? AND key < ?",
                (DELETED_FOLDER_KEY, DELETED_FOLDER_KEY[:-1] + ";"),
            )
        }
        conn.execute("DELETE FROM folders WHERE account_id=? AND project_id=?", (account, project_id))
        conn.executemany(
            "INSERT INTO folders(account_id, project_id, id, name, parent_id, sort_order, group_hub_id) "
            "VALUES (?, ?, ?, ?, ?, ?, ?)",
            [row for row in rows if row[2] not in gone],
        )


def move_to_project(target: str, folders: list[tuple[str, str, str]], convs: list[tuple[str, str]]) -> None:
    """Move folders ``(source project, folder id, new parent)`` and chats ``(chat id, folder)``
    of the signed-in account onto the ``target`` project, in one transaction."""
    account = account_rows.current()
    conn = db.connect()
    with db.write_txn(conn):
        for source, folder_id, parent_id in folders:
            conn.execute(
                "UPDATE folders SET project_id=?, parent_id=? WHERE account_id=? AND project_id=? AND id=?",
                (target, parent_id, account, source, folder_id),
            )
        for conv_id, folder_id in convs:
            conn.execute(
                "UPDATE conversations SET project_id=?, folder_id=? WHERE account_id=? AND id=?",
                (target, folder_id, account, conv_id),
            )
