"""``runs`` / ``run_entries`` / ``run_seen`` / ``path_index`` / ``blobs`` / ``watch_index``.

The journal (``backend/workspace/journal.py``) keeps its dict-shaped run
documents and all of its revert semantics; this module is the storage it used
to get from ``runs/<id>.json``, ``index.json``, ``catalog.json`` and
``blobs/<hash>.txt``. ``project_id`` is the ledger folder name the journal
already derives (the project slug).
"""

from __future__ import annotations

import hashlib
import json
import threading
import time
import zlib
from typing import Any, Iterable

from backend.store import db

_RUN_DOC_EXCLUDED = ("entries", "seen")
# Every run this process starts goes through this module, so a run older than its import
# was left ``running`` by an earlier start of the app.
_PROCESS_START = time.time()
_stale_closed: set[str] = set()  # db paths already swept in this process
_stale_lock = threading.Lock()


def _dumps(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False)


def _hash(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()[:16]


# In a run entry doc, a string over this many bytes is kept as a blob behind a
# {"$blob": hash} stub: the same editor script repeated in every step is stored once.
_DOC_INLINE_MAX = 16 * 1024
_BLOB_REF = "$blob"


def _spill(value: Any, blobs: dict[str, str]) -> Any:
    """*value* with its big strings as stubs; their texts go into *blobs* by hash."""
    if isinstance(value, str) and len(value.encode("utf-8")) > _DOC_INLINE_MAX:
        digest = _hash(value)
        blobs[digest] = value
        return {_BLOB_REF: digest}
    if isinstance(value, list):
        return [_spill(v, blobs) for v in value]
    if isinstance(value, dict):
        return {k: _spill(v, blobs) for k, v in value.items()}
    return value


def _fill(conn, value: Any) -> Any:
    if isinstance(value, dict) and len(value) == 1 and isinstance(value.get(_BLOB_REF), str):
        text = _read_blob(conn, value[_BLOB_REF])
        if text is None:
            raise ValueError(f"run entry blob {value[_BLOB_REF]} is missing")
        return text
    if isinstance(value, list):
        return [_fill(conn, v) for v in value]
    if isinstance(value, dict):
        return {k: _fill(conn, v) for k, v in value.items()}
    return value


def _stored_doc(entry: dict[str, Any], body: str) -> tuple[str, dict[str, str]]:
    """The entry doc as stored, and the texts it keeps as blobs."""
    if len(body.encode("utf-8")) <= _DOC_INLINE_MAX:
        return body, {}
    blobs: dict[str, str] = {}
    return _dumps(_spill(entry, blobs)), blobs


def _entry_doc(conn, doc: str) -> dict[str, Any]:
    value = json.loads(doc)
    return _fill(conn, value) if '"$blob"' in doc else value


# --------------------------------------------------------------------------- runs


def close_stale_runs(
    now: float | None = None, *, started_before: float | None = None, run_ids: Iterable[str] | None = None
) -> int:
    """Runs still ``running`` that nobody will finish become ``interrupted`` with
    ``ended = now``: those started before *started_before* (default: this process's
    start), or exactly *run_ids* (a dead agent host's runs). Returns how many."""
    now = time.time() if now is None else now
    ids = None if run_ids is None else [str(r) for r in run_ids]
    if ids == []:
        return 0
    where = "status='running'"
    args: list[Any] = []
    if ids is None:
        where += " AND started < ?"
        args.append(_PROCESS_START if started_before is None else started_before)
    else:
        where += f" AND run_id IN ({','.join('?' * len(ids))})"
        args.extend(ids)
    conn = db.connect()
    with db.write_txn(conn):
        cur = conn.execute(
            "UPDATE runs SET status='interrupted', ended=?, "
            "doc=json_set(doc, '$.status', 'interrupted', '$.ended', ?) WHERE " + where,  # noqa: S608 — placeholders only
            (now, now, *args),
        )
    return max(cur.rowcount, 0)


def _close_stale_once() -> None:
    """First ledger use in the app process sweeps runs an earlier start left open. Bridges
    and agent hosts start while the app's runs are live, so only the app process does it."""
    if not db.rebuilds_here():
        return
    key = str(db.db_path())
    if key in _stale_closed:
        return
    with _stale_lock:
        if key in _stale_closed:
            return
        _stale_closed.add(key)
    close_stale_runs()


def _assemble(conn, row) -> dict[str, Any]:
    run = json.loads(row["doc"])
    run["run_id"] = row["run_id"]
    entries = conn.execute("SELECT doc FROM run_entries WHERE run_id=? ORDER BY seq", (row["run_id"],)).fetchall()
    run["entries"] = [_entry_doc(conn, e[0]) for e in entries]
    seen = conn.execute("SELECT path, doc FROM run_seen WHERE run_id=?", (row["run_id"],)).fetchall()
    run["seen"] = {str(p): json.loads(d) for p, d in seen}
    return run


def run_get(project_id: str, run_id: str) -> dict[str, Any] | None:
    _close_stale_once()
    conn = db.connect()
    row = conn.execute("SELECT * FROM runs WHERE run_id=? AND project_id=?", (run_id, project_id)).fetchone()
    return None if row is None else _assemble(conn, row)


def runs_with_status(project_id: str, statuses: tuple[str, ...]) -> list[dict[str, str]]:
    """``{run_id, conv_id}`` of the runs in *statuses*, without loading their entries."""
    if not statuses:
        return []
    _close_stale_once()
    marks = ",".join("?" * len(statuses))
    rows = db.connect().execute(
        f"SELECT run_id, conv_id FROM runs WHERE project_id=? AND status IN ({marks}) ORDER BY started DESC",  # noqa: S608 — placeholders only
        (project_id, *statuses),
    ).fetchall()
    return [{"run_id": str(r["run_id"]), "conv_id": str(r["conv_id"])} for r in rows]


def active_work(since: float, *, max_files: int = 8) -> list[dict[str, Any]]:
    """Running runs in *every* project with the files they changed since *since*:
    ``{run_id, project_id, conv_id, group_id, ducky_name, files, last_ts}``, newest first.
    One query; what lets a chat see what the others are changing right now, and where."""
    _close_stale_once()
    rows = db.connect().execute(
        "SELECT r.run_id, r.project_id, r.conv_id, r.group_id, json_extract(r.doc, '$.ducky_name') AS ducky, "
        "e.path, MAX(e.ts) AS ts FROM runs r JOIN run_entries e ON e.run_id = r.run_id "
        "WHERE r.status='running' AND e.outcome='ok' AND e.ts>=? "
        "GROUP BY r.run_id, e.path ORDER BY ts DESC",
        (since,),
    ).fetchall()
    out: dict[str, dict[str, Any]] = {}
    for row in rows:
        run = out.setdefault(str(row["run_id"]), {
            "run_id": str(row["run_id"]), "project_id": str(row["project_id"]), "conv_id": str(row["conv_id"]),
            "group_id": str(row["group_id"]), "ducky_name": str(row["ducky"] or ""), "files": [],
            "last_ts": float(row["ts"]),
        })
        if len(run["files"]) < max_files:
            run["files"].append(str(row["path"]))
    return list(out.values())


def runs_docs(project_id: str) -> list[dict[str, Any]]:
    """Every run document in a project (the old ``glob('runs/*.json')``)."""
    _close_stale_once()
    conn = db.connect()
    rows = conn.execute("SELECT * FROM runs WHERE project_id=? ORDER BY started DESC", (project_id,)).fetchall()
    return [_assemble(conn, r) for r in rows]


def runs_brief(project_id: str) -> list[dict[str, Any]]:
    """``{run_id, started, status, archived}`` per run, newest first: what retention needs, from columns."""
    _close_stale_once()
    rows = db.connect().execute(
        "SELECT run_id, started, status, archived FROM runs WHERE project_id=? ORDER BY started DESC", (project_id,)
    ).fetchall()
    return [
        {"run_id": str(r["run_id"]), "started": float(r["started"] or 0.0), "status": str(r["status"]),
         "archived": bool(r["archived"])}
        for r in rows
    ]


def _entry_hashes(conn, run_id: str) -> dict[int, str]:
    return {int(r[0]): str(r[1]) for r in conn.execute("SELECT seq, hash FROM run_entries WHERE run_id=?", (run_id,))}


def run_put(project_id: str, run: dict[str, Any]) -> None:
    """Upsert the run row; sync entries and the seen map, touching only rows that changed.
    JSON, hashes and compression are made before the write lock is taken: every other
    write in every process waits for it."""
    _close_stale_once()
    conn = db.connect()
    doc = _dumps({k: v for k, v in run.items() if k not in _RUN_DOC_EXCLUDED})
    run_id = str(run["run_id"])
    entries = []
    packed: dict[str, bytes] = {}
    before = _entry_hashes(conn, run_id)
    for entry in run.get("entries") or []:
        body = _dumps(entry)
        seq, h = int(entry.get("seq") or 0), _hash(body)
        stored = None
        if before.get(seq) != h:
            stored = _stored_doc(entry, body)
            for digest, text in stored[1].items():
                if digest not in packed and not blob_exists(digest):
                    packed[digest] = _pack(text)
        entries.append((seq, h, entry, stored))
    raw_seen = run.get("seen") or {}
    seen = {str(p): _dumps(v) for p, v in raw_seen.items()} if isinstance(raw_seen, dict) else {}
    with db.write_txn(conn):
        owner = conn.execute("SELECT project_id FROM runs WHERE run_id=?", (run_id,)).fetchone()
        if owner is not None and owner["project_id"] != project_id:
            raise ValueError("Changeset run belongs to another project.")
        conn.execute(
            "INSERT INTO runs(run_id, project_id, conv_id, group_id, started, ended, status, archived, doc) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(run_id) DO UPDATE SET project_id=excluded.project_id, "
            "conv_id=excluded.conv_id, group_id=excluded.group_id, started=excluded.started, ended=excluded.ended, "
            "status=excluded.status, archived=excluded.archived, doc=excluded.doc",
            (
                run_id,
                project_id,
                str(run.get("conv_id") or ""),
                str(run.get("group_id") or ""),
                float(run.get("started") or 0.0),
                run.get("ended"),
                str(run.get("status") or "running"),
                1 if run.get("archived") else 0,
                doc,
            ),
        )
        existing = _entry_hashes(conn, run_id)
        for seq, h, entry, stored in entries:
            if existing.get(seq) == h:
                continue
            # None: another process changed this row since `before` was read.
            entry_doc, texts = stored or _stored_doc(entry, _dumps(entry))
            for digest, text in texts.items():
                _put_blob(conn, text, digest, packed.get(digest))
            conn.execute(
                "INSERT INTO run_entries(run_id, seq, path, ts, outcome, before_blob, after_blob, hash, doc) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(run_id, seq) DO UPDATE SET path=excluded.path, "
                "ts=excluded.ts, outcome=excluded.outcome, before_blob=excluded.before_blob, "
                "after_blob=excluded.after_blob, hash=excluded.hash, doc=excluded.doc",
                (
                    run_id,
                    seq,
                    str(entry.get("path") or ""),
                    float(entry.get("ts") or 0.0),
                    str(entry.get("outcome") or "ok"),
                    str(entry.get("before_blob") or ""),
                    str(entry.get("after_blob") or ""),
                    h,
                    entry_doc,
                ),
            )
        wanted = {seq for seq, *_ in entries}
        gone = [s for s in existing if s not in wanted]
        if gone:
            conn.executemany("DELETE FROM run_entries WHERE run_id=? AND seq=?", [(run_id, s) for s in gone])
        old_seen = {str(p): d for p, d in conn.execute("SELECT path, doc FROM run_seen WHERE run_id=?", (run_id,))}
        conn.executemany(
            "DELETE FROM run_seen WHERE run_id=? AND path=?", [(run_id, p) for p in old_seen if p not in seen]
        )
        conn.executemany(
            "INSERT INTO run_seen(run_id, path, doc) VALUES (?, ?, ?) "
            "ON CONFLICT(run_id, path) DO UPDATE SET doc=excluded.doc",
            [(run_id, p, d) for p, d in seen.items() if old_seen.get(p) != d],
        )


def run_delete(project_id: str, run_id: str) -> bool:
    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("DELETE FROM run_entries WHERE run_id=?", (run_id,))
        conn.execute("DELETE FROM run_seen WHERE run_id=?", (run_id,))
        cur = conn.execute("DELETE FROM runs WHERE run_id=? AND project_id=?", (run_id, project_id))
    return cur.rowcount > 0


def catalog(project_id: str) -> dict[str, dict[str, Any]]:
    """The old ``catalog.json``, derived: run_id -> {conv_id, group_id, started, archived}."""
    rows = db.connect().execute(
        "SELECT run_id, conv_id, group_id, started, archived FROM runs WHERE project_id=?", (project_id,)
    ).fetchall()
    return {
        str(r["run_id"]): {
            "conv_id": str(r["conv_id"]),
            "group_id": str(r["group_id"]),
            "started": float(r["started"]),
            "archived": bool(r["archived"]),
        }
        for r in rows
    }


def project_ids() -> list[str]:
    """Every project with runs."""
    return [str(r[0]) for r in db.connect().execute("SELECT DISTINCT project_id FROM runs").fetchall()]


def latest_entry_for_path(project_id: str, paths: list[str], *, since: float) -> dict[str, Any] | None:
    """Newest applied entry touching any of *paths* since *since* (the old parse-every-run)."""
    if not paths:
        return None
    marks = ",".join("?" for _ in paths)
    conn = db.connect()
    row = conn.execute(
        f"SELECT e.doc FROM run_entries e JOIN runs r ON r.run_id = e.run_id "
        f"WHERE r.project_id=? AND e.path IN ({marks}) AND e.ts>=? ORDER BY e.ts DESC LIMIT 1",
        (project_id, *paths, since),
    ).fetchone()
    return None if row is None else _entry_doc(conn, row[0])


# --------------------------------------------------------------------------- path index


def index_get(project_id: str) -> dict[str, Any]:
    rows = db.connect().execute("SELECT path, doc FROM path_index WHERE project_id=?", (project_id,)).fetchall()
    return {str(p): json.loads(d) for p, d in rows}


def index_replace(project_id: str, index: dict[str, Any]) -> None:
    """Set the index to exactly *index*, touching only rows that changed."""
    conn = db.connect()
    current = index_get(project_id)
    with db.write_txn(conn):
        for path in set(current) - set(index):
            conn.execute("DELETE FROM path_index WHERE project_id=? AND path=?", (project_id, path))
        for path, stamp in index.items():
            if current.get(path) == stamp:
                continue
            conn.execute(
                "INSERT INTO path_index(project_id, path, doc) VALUES (?, ?, ?) "
                "ON CONFLICT(project_id, path) DO UPDATE SET doc=excluded.doc",
                (project_id, str(path), _dumps(stamp)),
            )


# --------------------------------------------------------------------------- blobs


CODEC_ZLIB = 1  # blobs.codec: 0 plain text, 1 zlib of the UTF-8 text


def blob_text(stored: Any, codec: int | None) -> str:
    """A blob row's text, plain or zlib."""
    if isinstance(stored, (bytes, bytearray, memoryview)):
        raw = bytes(stored)
        return (zlib.decompress(raw) if codec == CODEC_ZLIB else raw).decode("utf-8", "replace")
    return "" if stored is None else str(stored)


def _read_blob(conn, digest: str) -> str | None:
    row = conn.execute("SELECT text, codec FROM blobs WHERE hash=?", (digest,)).fetchone()
    return None if row is None else blob_text(row[0], row[1])


def _pack(text: str) -> bytes:
    return zlib.compress(text.encode("utf-8"))


def _put_blob(conn, text: str, h: str, packed: bytes | None = None) -> str:
    """Inside a write: *text* zlib-compressed under *h*; ``size`` is the stored bytes.
    *packed*: the compressed text, made before the write lock was taken."""
    if conn.execute("SELECT 1 FROM blobs WHERE hash=?", (h,)).fetchone() is None:
        packed = packed or _pack(text)
        conn.execute(
            "INSERT OR IGNORE INTO blobs(hash, text, size, created, codec) VALUES (?, ?, ?, ?, ?)",
            (h, packed, len(packed), time.time(), CODEC_ZLIB),
        )
    return h


def blob_put(text: str, *, digest: str | None = None) -> str:
    from backend.workspace.paths import content_hash

    conn = db.connect()
    digest = digest or content_hash(text)
    if blob_exists(digest):
        return digest
    packed = _pack(text)
    with db.write_txn(conn):
        return _put_blob(conn, text, digest, packed)


def blob_get(digest: str) -> str | None:
    if not digest:
        return None
    return _read_blob(db.connect(), digest)


def blob_exists(digest: str) -> bool:
    return db.connect().execute("SELECT 1 FROM blobs WHERE hash=?", (digest,)).fetchone() is not None


def sweep_blobs() -> int:
    """Drop blobs no run entry, file version or message references (refcount query)."""
    conn = db.connect()
    with db.write_txn(conn):
        cur = conn.execute(
            "DELETE FROM blobs WHERE hash NOT IN (SELECT before_blob FROM run_entries WHERE before_blob<>'') "
            "AND hash NOT IN (SELECT after_blob FROM run_entries WHERE after_blob<>'') "
            "AND hash NOT IN (SELECT content_hash FROM file_versions) "
            "AND hash NOT IN (SELECT t.value FROM run_entries e, json_tree(e.doc) t "
            "WHERE e.doc LIKE '%\"$blob\"%' AND t.key='$blob')"
        )
    return cur.rowcount


# --------------------------------------------------------------------------- watch index


def watch_get(project_id: str) -> dict[str, str]:
    rows = db.connect().execute("SELECT path, hash FROM watch_index WHERE project_id=?", (project_id,)).fetchall()
    return {str(p): str(h) for p, h in rows}


def watch_replace(project_id: str, seen: dict[str, str]) -> None:
    conn = db.connect()
    current = watch_get(project_id)
    with db.write_txn(conn):
        for path in set(current) - set(seen):
            conn.execute("DELETE FROM watch_index WHERE project_id=? AND path=?", (project_id, path))
        for path, digest in seen.items():
            if current.get(path) == digest:
                continue
            conn.execute(
                "INSERT INTO watch_index(project_id, path, hash) VALUES (?, ?, ?) "
                "ON CONFLICT(project_id, path) DO UPDATE SET hash=excluded.hash",
                (project_id, path, digest),
            )
