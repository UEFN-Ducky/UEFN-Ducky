"""The skill search index: the same rows (and content hashes), the same vectors and the
same ranked results from both backends, on fixture packs in a temp folder.

Rows either backend wrote must stay valid for the other, so the index is written once by
each (``indexed_by``) and searched by both."""

from __future__ import annotations

import dataclasses
import json
from pathlib import Path

import pytest

from .parity_harness import plain

_PACKS = {
    "spawning": {
        "SKILL.md": (
            "---\nname: Spawning\ndescription: Spawn pads, player spawners and respawn rules.\n"
            "keywords: [spawn, respawn, pad]\nmetadata:\n  label: Spawning\n  version: 1.2.0\n---\n\n"
            "Place spawn pads where players start a round.\n\n## Spawn pad setup\n\nA spawn pad device sets where a "
            "team appears. Set **Team** and *Priority*.\n\n## Respawn timing ##\n\nRespawn waits five seconds.\n"
        ),
        "references/teams.md": (
            "---\nname: Teams\ndescription: Team spawning\nmetadata:\n  order: 2\n  load_condition: when teams matter\n---\n"
            "## Team colors\n\nEach team has a color.\n\n```verse\n## not a heading\nteam := 1\n```\n\n### Balance\n\nKeep teams even.\n"
        ),
        "references/zones.md": "## Safe zone\r\n\r\nPlayers in the zone take no damage.\r\n",
    },
    "niagara": {
        "SKILL.md": (
            "---\nname: Niagara\ndescription: \"Visual effects: particles, emitters\"\n---\n"
            "## Emitters\n\n" + ("Emitters spawn particles every frame. " * 60) + "\n\n" + ("Sparks glow and fade. " * 60)
            + "\n\n## Emitters\n\nA second section with the same heading.\n\n## Fire and smoke\n\nUse a GPU emitter for smoke; "
            "fire is a sprite renderer with an éclair of orange.\n"
        ),
    },
    "verse_basics": {
        "SKILL.md": "---\nname: Verse basics\ndescription: Writing Verse devices\n---\nEvery creative_device has OnBegin.\n",
        "references/effects.md": (
            "---\nname: Effects\nmetadata:\n  order: 1\n  always_on: true\n---\n"
            "Functions marked <transacts> can roll back. <decides> fails.\n"
        ),
        "references/empty.md": "",
    },
    "economy": {
        "SKILL.md": (
            "---\nname: Economy\ndescription: Currency and shops\nmetadata:\n  origin: store\n---\n"
            "## Wallet\n\nA wallet keeps each player's gold.\n\n## Shop\n\nItems cost gold; refunds go back to the wallet.\n"
        ),
    },
}

_QUERIES = [
    "spawn pad", "respawn", "team colors", "balance teams", "safe zone damage", "niagara", "niagara/core",
    "spawning/teams", "particles emitter", "smoke", "fire", "verse", "transacts", "rollback functions",
    "creative_device OnBegin", "wallet gold", "shop refunds", "currency", "how do I set up spawning", "éclair",
]


def _write(root: Path) -> list[tuple[str, Path, str, str]]:
    entries = []
    for pack, files in _PACKS.items():
        for rel, text in files.items():
            path = root / pack / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(text.encode("utf-8"))
        entries.append((pack, root / pack, "user", ""))
    return entries


@pytest.fixture
def packs(tmp_path, monkeypatch, request):
    """The fixture packs, and a Rust backend on the same ducky.db (no background indexing)."""
    monkeypatch.setenv("DUCKY_SEARCH_AUTOINDEX", "0")
    from backend.search import indexer, query

    indexer.reset_for_tests()
    query.reset_for_tests()
    rust = request.getfixturevalue("rust_store")
    yield rust, _write(tmp_path / "packs")
    indexer.reset_for_tests()
    query.reset_for_tests()


def _probe(rust, what: str, **body):
    status, reply = rust.request(f"/__rs/search/{what}", body)
    assert status == 200 and reply["ok"] is True, f"{what}: {status} {reply}"
    return reply["result"]


def _rows() -> list[dict]:
    from backend.store import db

    cur = db.connect().execute(
        "SELECT doc_key, source_key, kind, origin, plugin_id, pack_id, subskill_id, section, tool_name, scope, "
        "title, path, body, summary, meta, content_hash FROM search_docs ORDER BY doc_key"
    )
    return [dict(r) for r in cur.fetchall()]


def _vectors() -> dict[str, list[float]]:
    import numpy as np

    from backend.store import db

    cur = db.connect().execute("SELECT d.doc_key, v.vec FROM search_vecs v JOIN search_docs d ON d.id = v.doc_id")
    return {r[0]: np.frombuffer(r[1], dtype=np.float32).tolist() for r in cur.fetchall()}


def _close(a: dict[str, list[float]], b: dict[str, list[float]]) -> None:
    assert a.keys() == b.keys()
    for key in a:
        assert max(abs(x - y) for x, y in zip(a[key], b[key], strict=True)) <= 1e-5, key


def test_manifests_and_rows_are_pythons(packs):
    from backend.search import chunker, indexer

    rust, entries = packs
    for src in indexer.pack_sources_from_dirs(entries):
        made = _probe(rust, "manifest", root=str(src.root), pack_id=src.pack_id, kind="custom")
        assert made == plain(src.manifest), src.pack_id
        ours = _probe(rust, "pack_docs", pack_id=src.pack_id, root=str(src.root), manifest=src.manifest, origin=src.origin, plugin_id="")
        theirs = [dataclasses.asdict(d) for d in chunker.pack_docs(src.pack_id, src.root, src.manifest, origin=src.origin)]
        assert ours == plain(theirs), src.pack_id


def test_vectors_are_pythons(packs):
    from backend.search.embedder import get_embedder

    rust, _ = packs
    emb = get_embedder()
    if emb is None:
        pytest.skip("no search model in this checkout (build/fetch_search_model.py)")
    texts = ["spawn pad", "", "Niagara > Emitters\nparticles", "éclair " * 400, "[UNK] zzzqqq"]
    ours = _probe(rust, "embed", texts=texts)
    assert ours["model"] == emb.model_id
    _close(dict(enumerate(ours["vectors"])), dict(enumerate(emb.encode(texts).tolist())))


def test_both_backends_write_the_same_index(packs):
    from backend.search import indexer
    from backend.store.repos import search as repo

    rust, entries = packs
    indexer.index_packs(indexer.pack_sources_from_dirs(entries), prune=False)
    theirs, their_vecs, their_states = _rows(), _vectors(), plain(repo.states())
    repo.wipe()
    _probe(rust, "index_packs", entries=[[p, str(r), o, i] for p, r, o, i in entries], prune=False)
    assert _rows() == theirs
    _close(_vectors(), their_vecs)
    assert {k: v[0] for k, v in plain(repo.states()).items()} == {k: v[0] for k, v in their_states.items()}
    # Indexed again unchanged, every pack is skipped and nothing is written.
    again = _probe(rust, "index_packs", entries=[[p, str(r), o, i] for p, r, o, i in entries], prune=False)
    assert again == {"packs": 0, "skipped": len(entries), "added": 0, "changed": 0, "removed": 0}


def _same_rows(ours: list[dict], theirs: list[dict], query: str) -> None:
    # Cosine is rounded to 4 places from float32 math done two ways: compared within a step.
    def cut(rows):
        return [{**r, "match": {**r["match"], "meaning": None}} for r in rows]

    assert cut(ours) == cut(theirs), f"{query!r}:\n rust   {json.dumps(ours)}\n python {json.dumps(theirs)}"
    for mine, yours in zip(ours, theirs):
        a, b = mine["match"]["meaning"], yours["match"]["meaning"]
        assert (a is None) == (b is None) and (a is None or abs(a - b) <= 2e-4), query


@pytest.mark.parametrize("indexed_by", ["python", "rust"])
@pytest.mark.parametrize("meaning", [False, True], ids=["keywords", "keywords+meaning"])
def test_top10_results_are_pythons(packs, indexed_by, meaning):
    from backend.search import indexer, query

    rust, entries = packs
    if indexed_by == "python":
        indexer.index_packs(indexer.pack_sources_from_dirs(entries), prune=False)
    else:
        _probe(rust, "index_packs", entries=[[p, str(r), o, i] for p, r, o, i in entries], prune=False)
    query.reset_for_tests()
    for text in _QUERIES:
        theirs = plain(query.search(text, limit=10, context=query.Context(), refresh=False, use_meaning=meaning))
        ours = _probe(rust, "search", text=text, limit=10, use_meaning=meaning)
        _same_rows(ours, theirs, text)
    assert plain(query.search("spawn pad", limit=10, context=query.Context(), refresh=False))[0]["pack"] == "spawning"


def test_panel_search_query_and_status(packs, python):
    from backend.search import embedder, indexer

    if embedder.model_dir() is not None:
        # Python's answers here are recorded on a PC without the model (keyword-only scores);
        # Rust finds build/search-model whenever a release build fetched it on this PC.
        pytest.skip("recorded without the search model; this checkout has one")

    rust, entries = packs
    indexer.index_packs(indexer.pack_sources_from_dirs(entries), prune=False)
    for args in (("spawn pad",), ("niagara", "skills", 3), ("", "skills"), ("wallet", "tools", 5)):
        _, theirs = plain(python.call("search_query", *args))
        _, ours = plain(rust.call("search_query", *args))
        assert ours["ok"] is True and theirs["ok"] is True
        _same_rows(ours["result"]["results"], theirs["result"]["results"], str(args))
    _, theirs = plain(python.call("search_status"))
    _, ours = plain(rust.call("search_status"))
    for key in ("ok", "docs", "vectors", "sources", "model", "model_available"):
        assert ours["result"][key] == theirs["result"][key], key
