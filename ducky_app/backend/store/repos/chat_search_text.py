"""The chat search's words: the query as FTS5 reads it, and the few words shown around a hit."""

from __future__ import annotations

from backend.store import account_rows

PREVIEW_WORDS = 12


def fts_query(query: str) -> str:
    terms = [t.replace('"', '""') for t in query.split() if t.strip()]
    if not terms:
        return ""
    and_q = " ".join(f'"{t}"' for t in terms)
    if len(terms) > 1:
        joined = "_".join(terms)
        return f'({and_q}) OR "{joined}"'
    return and_q


def preview(text: str, query: str) -> str:
    """About a dozen words around the first one the query matched."""
    wanted = set(account_rows.words(query))
    chunks = text.split()
    at = next((i for i, chunk in enumerate(chunks) if wanted & set(account_rows.words(chunk))), 0)
    start = max(0, at - PREVIEW_WORDS // 2 + 1)
    shown = chunks[start:start + PREVIEW_WORDS]
    return ("…" if start else "") + " ".join(shown) + ("…" if start + PREVIEW_WORDS < len(chunks) else "")
