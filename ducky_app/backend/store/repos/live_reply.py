"""A running turn's reply, saved in steps that cost nearly the same at block 600 as at block 1.

A turn saves its reply every second or so. Encoding, hashing, sealing and writing all of it
each time made a turn cost its size times its saves (Dec 25 2026, 14 agents: 20 MB/s to the
disk, 300 MB more memory in 10 minutes). :class:`LiveReply` encodes each block once:

- A finished block is a part of its own, named ``["blocks", i, digest]`` in the row's
  envelope, which every reader of ``fmt`` 1 rows puts back (an older Ducky too). A big value
  in it (a tool's result, a file edit) is null there and a part too, named after its block:
  ``["blocks", i, "result", digest]``. The row holds the header, those names (some 60
  characters each) and the blocks still open.
- The row's hash (:func:`live_hash`) is made of the blocks' digests and the header. It can
  be worked out again from the message, so a copy that read a running row still knows
  whether it changed it (``chats._untouched``).
- The row's search words are left as they are until the turn's last save.

The last save (:meth:`LiveReply.at_end`) writes an ordinary row: normal hash, all words. Its
blocks are the agent adapter's own, never quite those saved while the turn ran (one field
more, another order), but their big values are the same: the row points at the parts that are
stored, and only the small rest is written. Written whole, 12 turns ending together put
300 MB on the disk and 400 MB in memory (Dec 27 2026).
"""

from __future__ import annotations

import functools
import hashlib
from typing import Any, Callable

from backend.store import account_rows

LIVE = "live"
"""How a running row's hash starts (a normal one is 16 hex digits)."""
# A finished block shorter than this stays in the row: its name would be as long.
PACK_MIN_CHARS = 128
# A block's value of this many characters or more is a part of its own. Every save writes its
# name again, so a smaller one would cost more over a long turn than the last save spares.
VALUE_MIN_CHARS = 4096
_RUNNING = ("pending", "running")


def is_live(row_hash: object) -> bool:
    return isinstance(row_hash, str) and row_hash.startswith(LIVE)


def block_digest(text: str, key: bytes) -> str:
    """A block's name: 128 bits of the keyed digest. Every save writes all the names."""
    return account_rows.part_digest(text, key)[:32]


def _header(message: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in message.items() if k != "blocks"}


def _hash_of(blocks: Any, message: dict[str, Any]) -> str:
    """*blocks*: a sha256 that has taken every block's digest; it is used up."""
    from backend.store.repos import chats as c

    blocks.update(c._dumps(_header(message)).encode("utf-8"))
    return LIVE + blocks.hexdigest()[:12]


def live_hash(message: Any, key: bytes) -> str:
    """The hash a running row holding *message* has; ``""`` when no running row holds such."""
    from backend.store.repos import chats as c

    blocks = message.get("blocks") if isinstance(message, dict) else None
    if not isinstance(blocks, list):
        return ""
    taken = hashlib.sha256()
    for block in blocks:
        taken.update(block_digest(c._dumps(block), key).encode())
    return _hash_of(taken, message)


class LiveParts(dict):
    """A running row's parts by digest. *before*: (the row's hash, its parts) as this turn
    last wrote it; while the row still has that hash its refs need not be read."""

    before: tuple[str, Any] = ("", ())


def _values(block: Any) -> dict[str, str] | None:
    """Each of the block's values as JSON; None for a block that is not a plain object."""
    from backend.store.repos import chats as c

    if not isinstance(block, dict) or not all(isinstance(name, str) for name in block):
        return None
    return {name: c._dumps(value) for name, value in block.items()}


def _joined(values: dict[str, str], out: Any = ()) -> str:
    """The block's JSON from its values', with those named in *out* as null."""
    from backend.store.repos import chats as c

    return "{" + ", ".join(f"{c._dumps(n)}: {'null' if n in out else text}" for n, text in values.items()) + "}"


def _name(i: int, digest: str, value: str = "") -> str:
    """A part's name in the row: block *i*, or one *value* of it."""
    from backend.store.repos import chats as c

    return f'["blocks", {i}, {c._dumps(value) + ", " if value else ""}"{digest}"]'


class _Block:
    """A block as it is stored: its big values, each a part, and the rest (*shell*)."""

    __slots__ = ("block", "digest", "chars", "shell", "shell_chars", "big")

    def __init__(self, block: Any, key: bytes, fresh: dict[str, str]) -> None:
        """*fresh* gets the texts by digest: the parts this block may need stored."""
        from backend.store.repos import chats as c

        self.block = block
        values = _values(block)
        text = c._dumps(block) if values is None else _joined(values)
        self.digest, self.chars = block_digest(text, key), len(text)
        big = {n: v for n, v in (values or {}).items() if n and len(v) >= VALUE_MIN_CHARS}
        self.big = {n: block_digest(v, key) for n, v in big.items()}
        shell = _joined(values, big) if values and big else text
        self.shell, self.shell_chars = block_digest(shell, key) if big else self.digest, len(shell)
        fresh[self.shell] = shell
        fresh.update((self.big[n], v) for n, v in big.items())

    def text(self) -> str:
        from backend.store.repos import chats as c

        return c._dumps(self.block)

    def shell_text(self) -> str:
        from backend.store.repos import chats as c

        return c._dumps({n: None if n in self.big else v for n, v in self.block.items()}) if self.big else self.text()

    def value_text(self, name: str) -> str:
        from backend.store.repos import chats as c

        return c._dumps(self.block[name])

    def finished(self) -> bool:
        return not (isinstance(self.block, dict) and self.block.get("status") in _RUNNING)


class _Row:
    """What the row holds of the first *n* blocks, in the row's own words."""

    __slots__ = ("n", "shown", "refs", "parts", "taken")

    def __init__(self) -> None:
        self.n = 0
        self.shown = ""  # ``null`` for a block that is a part, else the block
        self.refs = ""
        self.parts: dict[str, Callable[[], str]] = {}
        self.taken = hashlib.sha256()

    def copy(self) -> _Row:
        out = _Row()
        out.n, out.shown, out.refs = self.n, self.shown, self.refs
        out.parts, out.taken = dict(self.parts), self.taken.copy()
        return out

    def _part(self, digest: str, text: Callable[[], str], value: str = "") -> None:
        self.refs += (", " if self.refs else "") + _name(self.n, digest, value)
        self.parts[digest] = text  # made again only if the store lost the part

    def add(self, entry: _Block, part: bool) -> None:
        shown = "null"
        if not part:
            shown = entry.text()
        elif entry.shell_chars < PACK_MIN_CHARS:
            shown = entry.shell_text()
        else:
            self._part(entry.shell, entry.shell_text)  # before its values: they go into it
        if part:
            for name, digest in entry.big.items():
                self._part(digest, functools.partial(entry.value_text, name), name)
        self.shown += (", " if self.n else "") + shown
        self.taken.update(entry.digest.encode())
        self.n += 1


class LiveReply:
    """One run's encoder. Saves of a run are written one at a time, so it needs no lock.

    The message handed in owns its blocks: whoever changes a block replaces it, or a value
    in its own copy, never something inside a value (``runner._TurnCheckpoint``). A block
    equal to the one encoded before (the same values, compared by identity first) keeps its
    digest; any other is encoded again, wherever it stands."""

    def __init__(self) -> None:
        self._account = ""
        self._message: Any = None
        self._sealed: set[str] = set()  # parts sealed before: they are stored, or sealed again if not
        self._last: tuple[str, Any] = ("", ())
        self._start_over()

    def _start_over(self) -> None:
        self._blocks: list[_Block] = []
        self._seen: list[Any] = []  # each entry's block
        self._unfold()

    def _unfold(self) -> None:
        self._done = _Row()  # the finished blocks from the start on
        self._counted: tuple[int, int, set[str]] = (0, 0, set())

    def prepare(self, message: dict[str, Any]) -> tuple | None:
        """What ``chats.prepare_run_message`` returns, for the running row; None when the
        message has no blocks to go by (the normal way then)."""
        from backend.store import db
        from backend.store.repos import chats as c

        blocks = message.get("blocks")
        if not isinstance(blocks, list) or not blocks:
            return None
        account = account_rows.current()
        key = account_rows.ready(account)
        self._message = None
        if account != self._account:
            self._account, self._sealed = account, set()
            self._start_over()
        known, seen, last = self._blocks, self._seen, len(blocks) - 1
        del known[len(blocks):], seen[len(blocks):]
        fresh: dict[str, str] = {}
        start = self._done.n
        if start > last or seen[:start] != blocks[:start]:  # a finished block changed after all, or went
            self._unfold()
            start = 0
        for i in range(start, len(blocks)):
            block = blocks[i]
            if i < len(known) and seen[i] == block:
                continue
            known[i:i + 1], seen[i:i + 1] = [_Block(block, key, fresh)], [block]
        self._message = message

        new: dict[str, Any] = {}
        done = self._done
        while done.n < last and known[done.n].finished():
            entry = known[done.n]
            done.add(entry, entry.chars >= PACK_MIN_CHARS)
        row = done.copy()
        for i in range(done.n, len(known)):
            entry = known[i]
            row.add(entry, entry.chars >= c.PART_MIN_CHARS or (
                entry.chars >= PACK_MIN_CHARS and i != last and entry.finished()))
        for digest in row.parts.keys() - self._sealed:
            new[digest] = fresh.get(digest) or row.parts[digest]()

        def digest_of(text: str) -> str:
            return account_rows.part_digest(text, key)

        skeleton, refs, parts = c._split_parts({**message, "blocks": []}, digest_of)
        new.update(parts)
        fields = ", ".join(
            f"{c._dumps(str(k))}: " + (f"[{row.shown}]" if k == "blocks" else c._dumps(v)) for k, v in skeleton.items()
        )
        names = ", ".join(filter(None, (c._dumps(refs)[1:-1], row.refs)))
        body = f'{{"m": {{{fields}}}, "x": [{names}]}}' if names else f"{{{fields}}}"
        h = _hash_of(row.taken, message)
        params = (
            h,
            str(message.get("role") or ""),
            float(message.get("ts") or 0.0),
            str(message.get("run_id") or ""),
            None,  # the search words stay as they are
            account_rows.seal(body, account),
            c.FMT_PARTS if names else c.FMT_PLAIN,
        )
        sealed = c._seal_new_parts(db.connect(), new, account)
        self._sealed.intersection_update(row.parts)
        self._sealed.update(new.keys() & row.parts.keys())
        stored = LiveParts(row.parts)
        stored.update(parts)
        stored.before, self._last = self._last, (h, stored.keys())
        return message, account, h, (body, message, params, stored), sealed

    def at_end(self) -> _LastSave:
        """What the turn's last save hands on in this encoder's place."""
        return _LastSave(self)

    def finish(self, message: dict[str, Any]) -> tuple | None:
        """What ``chats.prepare_run_message`` returns, for the row as it stays: the same hash,
        words and message as the normal way, made block by block, with the values this run
        stored left where they are. None when the message has no blocks (the normal way then)."""
        from backend.store import db
        from backend.store.repos import chats as c

        blocks = message.get("blocks")
        if not isinstance(blocks, list) or not blocks or not all(isinstance(k, str) for k in message):
            return None
        account = account_rows.current()
        key = account_rows.ready(account)
        have = self._sealed if account == self._account else set()
        parts: dict[str, Any] = {}
        new: dict[str, str] = {}
        names: list[str] = []
        whole = hashlib.sha256()  # takes the message's JSON, piece by piece

        def part(digest: str, value: Any, text: str, name: str) -> None:
            parts[digest] = functools.partial(c._dumps, value)
            names.append(name)
            if digest not in have:
                new[digest] = text

        def shown_block(i: int, block: Any) -> str:
            values = _values(block)
            text = c._dumps(block) if values is None else _joined(values)
            whole.update(text.encode("utf-8"))
            if values is None:
                if len(text) < c.PART_MIN_CHARS:
                    return text
                digest = block_digest(text, key)
                part(digest, block, text, _name(i, digest))
                return "null"
            out = set()
            for name, value in values.items():
                if not name or len(value) < VALUE_MIN_CHARS:
                    continue
                digest = block_digest(value, key)
                if digest in have or len(value) >= c.PART_MIN_CHARS:
                    part(digest, block[name], value, _name(i, digest, name))
                    out.add(name)
            return _joined(values, out) if out else text

        fields: list[str] = []
        for k, v in message.items():
            start = c._dumps(k) + ": "
            whole.update(((", " if fields else "{") + start).encode("utf-8"))
            if k == "blocks":
                shown: list[str] = []
                for i, block in enumerate(blocks):
                    whole.update(b", " if i else b"[")
                    shown.append(shown_block(i, block))
                whole.update(b"]")
                fields.append(f"{start}[{', '.join(shown)}]")
                continue
            text = c._dumps(v)
            whole.update(text.encode("utf-8"))
            if len(text) >= c.PART_MIN_CHARS:
                digest = account_rows.part_digest(text, key)
                part(digest, v, text, c._dumps([k, digest]))
                text = "null"
            fields.append(start + text)
        whole.update(b"}")
        h = whole.hexdigest()[:16]
        body = ", ".join(fields)
        body = f'{{"m": {{{body}}}, "x": [{", ".join(names)}]}}' if names else f"{{{body}}}"
        params = (
            h,
            str(message.get("role") or ""),
            float(message.get("ts") or 0.0),
            str(message.get("run_id") or ""),
            " ".join(filter(None, (account_rows.blind_text(p, key) for p in c._search_pieces(message)))),
            account_rows.seal(body, account),
            c.FMT_PARTS if names else c.FMT_PLAIN,
        )
        sealed = c._seal_new_parts(db.connect(), new, account)
        stored = LiveParts(parts)
        stored.before = self._last
        self.__init__()  # the turn is over: nothing of it stays here
        return message, account, h, (body, message, params, stored), sealed

    def counts(
        self, message: Any, count: Callable[[dict[str, Any]], tuple[int, frozenset[str]]]
    ) -> tuple[int, frozenset[str]]:
        """``count(message)`` (tool calls, files written), counting each finished block once."""
        if message is not self._message:
            return count(message)

        def add(entries: list[_Block], calls: int, paths: set[str]) -> tuple[int, set[str]]:
            for entry in entries:
                c, p = count({"role": "assistant", "blocks": [entry.block]})
                calls += c
                paths |= p
            return calls, paths

        n, calls, paths = self._counted
        self._counted = (self._done.n, *add(self._blocks[n:self._done.n], calls, paths))
        n, calls, paths = self._counted
        calls, paths = add(self._blocks[n:], calls, set(paths))
        return calls, frozenset(paths)


class _LastSave:
    """A run's encoder as the turn's last save uses it (see :meth:`LiveReply.finish`)."""

    def __init__(self, live: LiveReply) -> None:
        self._live = live

    def prepare(self, message: dict[str, Any]) -> tuple | None:
        return self._live.finish(message)

    def counts(
        self, message: Any, count: Callable[[dict[str, Any]], tuple[int, frozenset[str]]]
    ) -> tuple[int, frozenset[str]]:
        return count(message)
