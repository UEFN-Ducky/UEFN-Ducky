"""Saving a running reply costs the same at block 600 as at block 10, and nothing of it is
lost or changed: read back whole, after a kill, with a block changed late, by an older Ducky."""

from __future__ import annotations

import json
import random
import time

import pytest

from backend.agent.coding_agents import runner
from backend.store import account_rows, db
from backend.store.repos import chats as repo
from backend.store.repos import live_reply
from frontend.settings import PanelSettings
from frontend.ui_web.chats import saves as chat_saves
from frontend.ui_web.chats.conversations import create_conversation, load_conversation
from frontend.ui_web.chats.saves import flush_chat_saves, park_messages, save_conversation

BLOCKS = 600
RESULT = ("const Größe : int = 3 # „Haus“ 🦆 goblin\n" * 420)[:17_000]


@pytest.fixture(autouse=True)
def _flushed():
    yield
    flush_chat_saves()


def _json(value) -> str:
    return json.dumps(value, ensure_ascii=False, default=str)


def _chat(root: str, old: int = 1):
    conv = load_conversation(create_conversation(PanelSettings.load(), "", title="cost", project_root=root).id, root)
    conv.messages = [
        {"role": "assistant" if i % 2 else "user", "content": f"old {i}", "ts": i,
         **({"blocks": [_tool(i, "old")]} if i % 2 else {})}
        for i in range(2 * old - 1)
    ]
    save_conversation(conv, root, wait=True)
    return conv


def _tool(i: int, result: str, status: str = "success") -> dict:
    return {"type": "tool_call", "id": f"t{i}", "name": "workspace_write_file", "status": status,
            "arguments": {"path": f"Content/f{i}.verse"}, "result": {"ok": True, "data": f"{i} {result}", "hint": ""}}


def _save(conv, blocks: list, live, **extra) -> dict:
    message = {"role": "assistant", "content": "", "text": "", "ts": time.time(), "run_id": "r1", "incomplete": True,
               "blocks": [dict(b) if isinstance(b, dict) else b for b in blocks], **extra}
    chat_saves.upsert_in_flight_assistant(conv, message, run_id="r1", live=live)
    assert flush_chat_saves(conv.id)
    return message


def _row(conv_id: str) -> tuple:
    return db.connect().execute(
        "SELECT hash, body, fmt, text, id FROM messages WHERE conv_id=? ORDER BY seq DESC LIMIT 1", (conv_id,)
    ).fetchone()


def _refs(conv_id: str) -> int:
    return db.connect().execute(
        "SELECT count(*) FROM message_part_refs WHERE message_id=?", (_row(conv_id)[4],)
    ).fetchone()[0]


def _parts_as_before(conn, envelope: dict, message_id: int) -> dict:
    """An older Ducky's reader, as released before running rows had parts of whole blocks."""
    import zlib

    account = account_rows.current()
    texts = {
        str(h): zlib.decompress(account_rows.open_blob(bytes(data), account)).decode("utf-8")
        for h, data in conn.execute(
            "SELECT p.hash, p.data FROM message_parts p JOIN message_part_refs r ON r.hash = p.hash WHERE r.message_id=?",
            (message_id,),
        )
    }
    message = envelope["m"]
    for ref in envelope.get("x") or []:
        *path, digest = ref
        target = message
        for step in path[:-1]:
            target = target[step]
        target[path[-1]] = json.loads(texts[str(digest)])
    return message


def test_the_600th_save_handles_as_little_as_the_10th(tmp_path, monkeypatch) -> None:
    conv = _chat(str(tmp_path))
    park_messages(conv, "r1")
    handled = [0]
    real_dumps, real_seal = repo._dumps, account_rows.seal

    def dumps(value):
        text = real_dumps(value)
        handled[0] += len(text)
        return text

    def seal(text, account):
        handled[0] += len(text)
        return real_seal(text, account)

    monkeypatch.setattr(repo, "_dumps", dumps)
    monkeypatch.setattr(account_rows, "seal", seal)
    monkeypatch.setattr(account_rows, "blind_text", lambda *a: pytest.fail("a running save made search words"))
    live, blocks = live_reply.LiveReply(), []
    sizes, times = [], []
    message = {}
    for i in range(BLOCKS):
        blocks.append(_tool(i, RESULT))
        before, began = handled[0], time.perf_counter()
        message = _save(conv, blocks, live)
        times.append(conv._save_cost_s)
        sizes.append(handled[0] - before)
        assert time.perf_counter() - began < 30
    whole = len(real_dumps(message))
    assert whole > 10_000_000
    # The fastest around the 10th and the 600th: what else runs on the PC only ever makes a save slower.
    early, late = min(times[5:25]), min(times[-21:])
    print(f"\nreply of {BLOCKS} blocks, {whole / 1e6:.1f} MB: characters handled per save {sizes[9]} -> {sizes[-1]}, "
          f"time {early * 1000:.1f} -> {late * 1000:.1f} ms")
    # A save handles its newest block and one short name per block.
    assert sizes[-1] < 100_000
    # Not flat: the row names every block, and sealing it (DPAPI, 0.055 ms a KB) is what grows.
    # Measured 1.4 -> 3.4 ms (2.4 times); saving the reply whole took 197 ms at block 600.
    assert late < 4 * early, (early, late)
    assert _json(repo.messages_get(conv.id)[-1]) == _json(message)


def test_the_reply_reads_back_exactly_at_every_step(tmp_path) -> None:
    conv = _chat(str(tmp_path))
    live, blocks = live_reply.LiveReply(), []

    def check() -> None:
        message = _save(conv, blocks, live)
        row = _row(conv.id)
        assert live_reply.is_live(row[0]) and row[3] == ""
        # The process is killed here: whoever opens the database next reads this.
        assert _json(repo.messages_get(conv.id)[-1]) == _json(message)
        envelope = json.loads(account_rows.open_text(row[1], account_rows.current()))
        old = _parts_as_before(db.connect(), envelope, row[4]) if row[2] == repo.FMT_PARTS else envelope
        assert _json(old) == _json(message)
        assert row[0] == live_reply.live_hash(json.loads(_json(message)), account_rows.chat_key(account_rows.current()))

    blocks.append({"type": "thinking", "text": "hm"})
    check()
    blocks[0]["duration_ms"] = 12  # comes late
    check()
    blocks.append(_tool(1, "", "pending"))
    check()
    blocks[1] = _tool(1, RESULT)
    blocks.append(_tool(2, RESULT, "running"))
    check()
    blocks[2]["status"] = "success"
    blocks += [{"type": "text", "text": "é" * 300}, "loose", {"type": "text", "text": "x" * 9000}]
    check()
    blocks[1]["file_edits"] = [{"path": "a", "before": RESULT, "after": RESULT + "!"}]  # long finished, changed late
    blocks.append(dict(blocks[1]))  # the same block twice is one part
    check()
    del blocks[3:]  # shorter than before
    check()
    assert _refs(conv.id) == 5  # two calls and their results, and the first one's edits


def test_parts_no_row_uses_go_and_a_lost_one_is_made_again(tmp_path) -> None:
    conv = _chat(str(tmp_path))
    live = live_reply.LiveReply()
    blocks = [_tool(i, RESULT) for i in range(4)]
    _save(conv, blocks, live)
    count = "SELECT count(*) FROM message_parts"
    assert db.connect().execute(count).fetchone()[0] == 8  # four calls and their results
    blocks[0] = _tool(0, "short and new " * 20)
    _save(conv, blocks, live)
    assert db.connect().execute(count).fetchone()[0] == 7 == _refs(conv.id)
    # Another writer removed the row; the encoder believes its parts are stored.
    with db.write_txn(db.connect()):
        db.connect().execute("DELETE FROM messages WHERE id=?", (_row(conv.id)[4],))
    assert db.connect().execute(count).fetchone()[0] == 0
    message = _save(conv, blocks, live, content="again")
    assert _json(repo.messages_get(conv.id)[-1]) == _json(message)


def _adapters(block: dict) -> dict:
    """The same call as an agent adapter hands it over at the end: a field more, another order."""
    if block["type"] != "tool_call":
        return dict(block)
    return {"type": "tool_call", "id": block["id"], "name": block["name"], "arguments": block["arguments"],
            "started": 1798390000.25, "duration_ms": 12, "result": dict(block["result"]), "status": block["status"]}


class _Written:
    """Bytes sealed for the store, and how many parts were packed."""

    def __init__(self, monkeypatch) -> None:
        self.bytes = self.parts = 0
        seal, seal_blob = account_rows.seal, account_rows.seal_blob

        def count(sealed, part: int):
            self.bytes += len(sealed)
            self.parts += part
            return sealed

        monkeypatch.setattr(account_rows, "seal", lambda text, account: count(seal(text, account), 0))
        monkeypatch.setattr(account_rows, "seal_blob", lambda data, account: count(seal_blob(data, account), 1))

    def take(self) -> tuple[int, int]:
        out = self.bytes, self.parts
        self.bytes = self.parts = 0
        return out


def test_the_last_save_writes_only_what_is_not_stored(tmp_path, monkeypatch) -> None:
    rng = random.Random(5)  # texts that hardly pack, or the sizes would say little
    letters = "abcdefghijklmnopqrstuvwxyz0123456789 _éß"
    blocks = [_tool(i, "".join(rng.choices(letters, k=17_000))) for i in range(BLOCKS)]
    for i in (3, BLOCKS - 1):
        blocks[i]["arguments"]["note"] = f"needle{i}"
    final = [_adapters(b) for b in blocks]
    for i in (7, 400):  # changed at the very end
        final[i] = _adapters(_tool(i, f"cut text {i} " * 900, "error"))
    message = {"content": "done", "ts": 77.0}
    written = _Written(monkeypatch)

    whole = _chat(str(tmp_path))
    written.take()
    _save(whole, final, None, **message)
    before, _ = written.take()
    with db.write_txn(db.connect()):  # nothing of it stays for the next chat to share
        db.connect().execute("DELETE FROM messages WHERE conv_id=?", (whole.id,))
    assert db.connect().execute("SELECT count(*) FROM message_parts").fetchone()[0] == 0

    conv = _chat(str(tmp_path))
    live = live_reply.LiveReply()
    for n in range(50, BLOCKS + 1, 50):
        _save(conv, blocks[:n], live)
    written.take()
    last = _save(conv, final, live.at_end(), **message)
    after, packed = written.take()
    size = len(_json(last))
    print(f"\nlast save of a {size / 1e6:.1f} MB reply: {before / 1e6:.2f} MB written before, {after / 1e6:.2f} MB now; "
          f"{packed} new parts of {BLOCKS}")
    assert size > 10_000_000 and after < 0.05 * size and packed == 2

    row = _row(conv.id)
    assert row[0] == repo._hash(_json(last)) and row[2] == repo.FMT_PARTS
    assert _json(repo.messages_get(conv.id)[-1]) == _json(last)
    envelope = json.loads(account_rows.open_text(row[1], account_rows.current()))
    assert _json(_parts_as_before(db.connect(), envelope, row[4])) == _json(last)
    project = repo.conv_project_id(conv.id)
    for word in ("needle3", f"needle{BLOCKS - 1}", "done"):
        assert conv.id in [h["conv_id"] for h in repo.search_messages(project, word)], word
    # The chat saved whole after it leaves the row alone.
    messages = repo.messages_get(conv.id)
    written.take()
    stats = repo.conv_save(project, conv.to_dict(), messages=messages)
    assert (stats["path"], stats["updated"], stats["inserted"]) == ("full", 0, 0) and written.take()[1] == 0
    assert _row(conv.id)[:2] == row[:2]


@pytest.mark.parametrize("saved_before", [True, False])
def test_the_last_row_is_the_one_the_normal_way_makes(tmp_path, saved_before) -> None:
    big = "é „Z“ 🦆 " * 1200
    blocks = [
        _tool(0, big), _tool(1, "small"), {"type": "thinking", "text": "hm " * 500, "duration_ms": 3}, "loose " * 2000, None, 7, {},
        {"type": "text", "text": big, 5: {"a": 1.5, None: True}}, _tool(0, big), {"": big, "b": [big, big]},
        {**_tool(9, "r"), "arguments": {"content": "goblin café " * 400}, "result": {"ok": False, "hint": "why " * 400}},
    ]
    conv, plain = _chat(str(tmp_path)), _chat(str(tmp_path))
    live = live_reply.LiveReply()
    if saved_before:
        _save(conv, blocks, live)
    extra = {"content": "the end " * 2000, "ts": 5.0, "attachments": [{"path": "a.png"}]}
    last = _save(conv, blocks, live.at_end(), **extra)
    _save(plain, blocks, None, **extra)
    mine, theirs = _row(conv.id), _row(plain.id)
    assert (mine[0], mine[3]) == (theirs[0], theirs[3]) and mine[0] == repo._hash(_json(last))
    with repo._opened_lock:
        repo._opened.clear()
        repo._opened_size = 0
    assert _json(repo.messages_get(conv.id)[-1]) == _json(repo.messages_get(plain.id)[-1]) == _json(json.loads(_json(last)))


def test_the_last_save_leaves_a_shared_part_to_its_other_row(tmp_path) -> None:
    one, two = _chat(str(tmp_path)), _chat(str(tmp_path))
    blocks = [_tool(i, RESULT) for i in range(3)]
    live = live_reply.LiveReply()
    for conv, encoder in ((one, live), (two, live_reply.LiveReply())):
        kept = _save(conv, blocks, encoder)
    last = _save(one, [_adapters(_tool(i, f"new {i}")) for i in range(3)], live.at_end())
    assert _refs(one.id) == 0 and _refs(two.id) == 6
    assert _json(repo.messages_get(one.id)[-1]) == _json(last)
    assert _json(repo.messages_get(two.id)[-1]) == _json(kept)


def test_a_whole_turn_ends_without_packing_its_results_again(tmp_path, monkeypatch) -> None:
    root = str(tmp_path)
    conv = _chat(root)
    ckpt = runner._TurnCheckpoint(conv, "claude", "r1", project_root=root)
    park_messages(conv, "r1")
    push = ckpt.wrap(lambda _ev: None)
    for i in range(4):
        call = {"id": f"t{i}", "name": "Read", "arguments": {"path": f"n{i}"}}
        push({"type": "tool", "tool": call})
        push({"type": "tool_done", "tool": {**call, "status": "success", "result": f"{i} {RESULT}"}})
    ckpt.flush()
    flush_chat_saves(conv.id)
    assert live_reply.is_live(_row(conv.id)[0])
    ckpt.close()
    written = _Written(monkeypatch)
    runner._emit_assistant(conv, agent_id="claude", reply="done", push=lambda _ev: None, run_id="r1", streamed=True,
                           blocks=[_adapters(b) for b in ckpt.blocks], live=ckpt.last_save())
    assert written.take()[1] == 0
    stored = load_conversation(conv.id, root).messages[-1]
    assert stored["content"] == "done" and _json(stored["blocks"]) == _json([_adapters(b) for b in ckpt.blocks])
    assert _row(conv.id)[0] == repo._hash(_json(stored))

    failed = runner._TurnCheckpoint(conv, "claude", "r2", project_root=root)
    failed.blocks = [_tool(0, RESULT)]
    failed.flush(error="it broke")
    flush_chat_saves(conv.id)
    row = _row(conv.id)
    assert not live_reply.is_live(row[0]) and repo.messages_get(conv.id)[-1]["error"] == "it broke"


def test_the_last_save_is_an_ordinary_row_with_its_words(tmp_path) -> None:
    conv = _chat(str(tmp_path))
    project = repo.conv_project_id(conv.id)
    blocks = [{**_tool(i, "x " * 200), "arguments": {"note": f"needle{i}"}} for i in range(5)]
    _save(conv, blocks, live_reply.LiveReply())
    assert repo.search_messages(project, "needle3") == []
    message = _save(conv, blocks, None)
    row = _row(conv.id)
    assert row[0] == repo._hash(_json(message)) and row[2] == repo.FMT_PLAIN and _refs(conv.id) == 0
    assert db.connect().execute("SELECT count(*) FROM message_parts").fetchone()[0] == 0
    assert [h["conv_id"] for h in repo.search_messages(project, "needle3")] == [conv.id]
    db.connect().execute("INSERT INTO message_fts(message_fts) VALUES('integrity-check')")


def test_a_copy_that_read_a_running_row_never_writes_over_a_newer_one(tmp_path) -> None:
    root = str(tmp_path)
    conv = _chat(root)
    live, blocks = live_reply.LiveReply(), [_tool(0, RESULT)]
    _save(conv, blocks, live)
    msgs, rev, hashes = repo.messages_get_rev(conv.id, with_hashes=True)
    assert live_reply.is_live(hashes[-1])
    blocks.append(_tool(1, RESULT))
    newest = _save(conv, blocks, live)
    for changed in (False, True):
        mine = [dict(m) for m in msgs]
        if changed:
            mine[-1]["content"] = "changed by this copy"
        stats = repo.conv_save(repo.conv_project_id(conv.id), conv.to_dict(), messages=mine, dirty_from=1,
                               expect_rev=rev, base_hashes=hashes)
        assert stats["theirs"] == ([] if changed else [1])
        assert _json(repo.messages_get(conv.id)[-1]) == _json(mine[-1] if changed else newest)


def test_a_running_turn_holds_its_own_reply_only(tmp_path) -> None:
    root = str(tmp_path)
    conv = _chat(root, old=20)
    before = repo.messages_get(conv.id)
    ckpt = runner._TurnCheckpoint(conv, "claude", "r1", project_root=root)
    park_messages(conv, "r1")
    assert conv._parked is not None and conv._messages == []
    ckpt.seed()
    push = ckpt.wrap(lambda _ev: None)
    for i in range(3):
        push({"type": "tool", "tool": {"id": f"t{i}", "name": "workspace_write_file", "arguments": {"path": f"n{i}"}}})
        push({"type": "tool_done", "tool": {"id": f"t{i}", "name": "workspace_write_file", "status": "success", "result": "x"}})
    ckpt.flush()
    flush_chat_saves(conv.id)
    assert conv._parked is not None and conv._messages == []
    stored = load_conversation(conv.id, root)
    assert _json(stored.messages[:-1]) == _json(before) and len(stored.messages[-1]["blocks"]) == 3
    assert (stored.tool_call_count, stored.file_count) == (19 + 3, 19 + 3)
    ckpt.close()
    runner._emit_assistant(conv, agent_id="claude", reply="done", push=lambda _ev: None, run_id="r1", streamed=True,
                           blocks=ckpt.blocks, terminal_session_id="term")
    assert conv._messages == []  # not even the end of the turn read the chat
    stored = load_conversation(conv.id, root)
    assert _json(stored.messages[:-1]) == _json(before)
    assert stored.messages[-1]["content"] == "done" and not stored.messages[-1].get("incomplete")
    assert (stored.terminal_session_id, stored.tool_call_count, stored.file_count) == ("term", 22, 22)
    assert not live_reply.is_live(_row(conv.id)[0])
    assert _json(conv.messages) == _json(stored.messages)  # asked for: read again
    conv.messages.append({"role": "user", "content": "next"})
    conv.mark_dirty(len(conv.messages) - 1)
    save_conversation(conv, root, wait=True)
    assert [m["content"] for m in repo.messages_get(conv.id)[-2:]] == ["done", "next"]


def test_someone_elses_row_in_the_middle_of_a_turn_stays(tmp_path) -> None:
    root = str(tmp_path)
    conv = _chat(root)
    park_messages(conv, "r1")
    live, blocks = live_reply.LiveReply(), [_tool(0, "a")]
    _save(conv, blocks, live)
    repo.upsert_run_message(conv.id, "", {"role": "user", "content": "from the window", "ts": 9.0}, updated=9.0)
    for i in (1, 2):
        blocks.append(_tool(i, "b"))
        _save(conv, blocks, live)
    stored = load_conversation(conv.id, root)
    assert [(m["role"], len(m.get("blocks") or [])) for m in stored.messages] == [
        ("user", 0), ("assistant", 1), ("user", 0), ("assistant", 3)]
    _save(conv, blocks, live)
    stored = load_conversation(conv.id, root)
    assert stored.tool_call_count == 4 and conv._messages == []


def test_a_reply_that_never_landed_is_written_with_the_chat(tmp_path, monkeypatch) -> None:
    root = str(tmp_path)
    conv = _chat(root)
    park_messages(conv, "r1")
    _save(conv, [_tool(0, "a")], live_reply.LiveReply())
    real = repo.upsert_run_message
    monkeypatch.setattr(repo, "upsert_run_message", lambda *a, **kw: (_ for _ in ()).throw(OSError("disk")))
    chat_saves.upsert_in_flight_assistant(conv, {"role": "assistant", "content": "the end", "ts": 5.0}, run_id="r1")
    flush_chat_saves(conv.id)
    monkeypatch.setattr(repo, "upsert_run_message", real)
    assert repo.messages_get(conv.id)[-1]["content"] == ""
    save_conversation(conv, root, wait=True)
    assert [m["content"] for m in repo.messages_get(conv.id)] == ["old 0", "the end"]


def test_a_copy_with_changes_or_older_than_the_store_is_not_let_go(tmp_path) -> None:
    root = str(tmp_path)
    conv = _chat(root)
    conv.messages[0]["content"] = "edited"
    conv.mark_dirty(0)
    park_messages(conv, "r1")
    assert conv._parked is None and conv._messages
    save_conversation(conv, root, wait=True)
    repo.upsert_run_message(conv.id, "", {"role": "user", "content": "elsewhere", "ts": 9.0}, updated=9.0)
    park_messages(conv, "r1")
    assert conv._parked is None and conv.messages[0]["content"] == "edited"


def test_the_next_save_waits_by_what_the_last_one_took(tmp_path) -> None:
    from types import SimpleNamespace

    conv = SimpleNamespace(id="pace")
    ckpt = runner._TurnCheckpoint(conv, "claude", "r1")
    assert ckpt._every() == runner._CHECKPOINT_EVERY_S
    for cost, wait in ((0.001, 0.8), (0.1, 2.0), (3.0, 10.0)):
        conv._save_cost_s = cost
        assert ckpt._every() == pytest.approx(wait)
    conv._save_cost_s = 0.001
    for kb, wait in ((4, 0.8), (96, 3.0), (2000, 10.0)):
        conv._save_row_bytes = kb * 1024
        assert ckpt._every() == pytest.approx(wait)


def test_a_save_tells_the_turn_how_big_its_row_was(tmp_path) -> None:
    conv = _chat(str(tmp_path))
    live, blocks = live_reply.LiveReply(), [_tool(i, RESULT) for i in range(3)]
    _save(conv, blocks, live)
    small = conv._save_row_bytes
    stored = db.connect().execute("SELECT length(body) FROM messages WHERE conv_id=? ORDER BY seq DESC LIMIT 1", (conv.id,))
    assert small == stored.fetchone()[0]
    blocks += [_tool(i, f"{i} {RESULT}") for i in range(3, 60)]
    _save(conv, blocks, live)
    assert conv._save_row_bytes > 3 * small  # the names of the finished blocks


def test_nobody_else_can_change_a_block_the_checkpoint_holds() -> None:
    from types import SimpleNamespace

    ckpt = runner._TurnCheckpoint(SimpleNamespace(id="own"), "claude", "r1")
    arguments, edits = {"path": "a", "more": [1]}, [{"path": "a", "after": "x"}]
    ckpt._ingest({"type": "tool", "tool": {"id": "t", "name": "Edit", "arguments": arguments}})
    ckpt._ingest({"type": "tool_done", "tool": {"id": "t", "name": "Edit", "result": "ok", "fileEdits": edits}})
    ckpt.close()
    arguments["more"].append(2)
    edits[0]["after"] = "y"
    assert ckpt.blocks[0]["arguments"] == {"path": "a", "more": [1]}
    assert ckpt.blocks[0]["file_edits"] == [{"path": "a", "after": "x"}]
