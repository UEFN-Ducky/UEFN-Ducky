"""What ducky_read_chat answers: a chat's messages as rows, paged back or searched."""

from __future__ import annotations

import json
from typing import Any

MAX_MESSAGE_CHARS = 8000
MAX_READ_MESSAGES = 80
MAX_TOOL_ARGS_CHARS = 2000
# A search answers this many hits, newest first, each this many characters each side of it.
MAX_HITS = 30
SNIPPET_CHARS = 300


def truncate_text(text: str, limit: int = MAX_MESSAGE_CHARS) -> str:
    text = str(text or "")
    if len(text) <= limit:
        return text
    return text[: limit - 1] + "…"


def tool_result_text(block: dict[str, Any]) -> str:
    """What a tool call answered, as text."""
    result = block.get("result")
    data = result.get("data") if isinstance(result, dict) else None
    if isinstance(data, str) and data:
        return data
    llm = block.get("llm_content")
    return llm if isinstance(llm, str) and llm else json.dumps(result, ensure_ascii=False)


def serialize_rows(rows: list[tuple[int, dict[str, Any]]]) -> list[dict[str, Any]]:
    """Paging back: each row with its ``index``, its text, and each tool call with its
    arguments and result."""
    out: list[dict[str, Any]] = []
    for index, m in rows:
        content = m.get("content", "")
        if isinstance(content, str) and content.strip():
            out.append({"index": index, "role": str(m.get("role", "")), "content": truncate_text(content), "ts": m.get("ts")})
        for block in m.get("blocks") or []:
            if block.get("type") != "tool_call":
                continue
            out.append({
                "index": index, "role": "tool", "name": block.get("name", "?"), "status": block.get("status", "?"),
                "arguments": truncate_text(json.dumps(block.get("arguments"), ensure_ascii=False), MAX_TOOL_ARGS_CHARS),
                "result": truncate_text(tool_result_text(block)), "ts": m.get("ts"),
            })
    return out


def message_fields(m: dict[str, Any]) -> list[tuple[str, str]]:
    """What a search reads of one message: ``(where, text)``."""
    out: list[tuple[str, str]] = []
    content = m.get("content")
    if isinstance(content, str) and content:
        out.append(("content", content))
    for block in m.get("blocks") or []:
        kind = block.get("type") if isinstance(block.get("type"), str) else ""
        if kind == "tool_call":
            name = block.get("name") if isinstance(block.get("name"), str) else ""
            out.append((f"tool {name} arguments", f"{name} {json.dumps(block.get('arguments'), ensure_ascii=False)}"))
            out.append((f"tool {name} result", tool_result_text(block)))
        elif isinstance(block.get("text"), str) and block["text"]:
            out.append((kind, block["text"]))
    return out


def lower_chars(text: str) -> str:
    """Each character lowercased to one character, so a hit's position is the text's."""
    return "".join((c.lower() or c)[0] for c in text)


def snippet(text: str, needle: str) -> str | None:
    """The first case-insensitive ``needle`` (lowercased) in ``text``, with ``SNIPPET_CHARS`` each side."""
    if not needle or len(needle) > len(text):
        return None
    at = lower_chars(text).find(needle)
    if at < 0:
        return None
    start, end = max(0, at - SNIPPET_CHARS), min(len(text), at + len(needle) + SNIPPET_CHARS)
    return ("…" if start > 0 else "") + text[start:end] + ("…" if end < len(text) else "")


def search_rows(messages: list[dict[str, Any]], query: str, before: int) -> tuple[list[dict[str, Any]], int]:
    """The messages before ``before`` that say ``query``, newest first (at most ``MAX_HITS``),
    and the lowest index searched."""
    needle = lower_chars(query)
    hits: list[dict[str, Any]] = []
    for index in range(before - 1, -1, -1):
        if len(hits) == MAX_HITS:
            return hits, index + 1
        m = messages[index]
        for place, text in message_fields(m):
            found = snippet(text, needle)
            if found is not None:
                role = "tool" if place.startswith("tool ") else str(m.get("role", ""))
                hits.append({"index": index, "role": role, "where": place, "snippet": found, "ts": m.get("ts")})
                break
    return hits, 0


def serialize_messages(messages: list[dict[str, Any]]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for m in messages[-MAX_READ_MESSAGES:]:
        role = str(m.get("role", ""))
        content = m.get("content", "")
        if isinstance(content, str) and content.strip():
            out.append({"role": role, "content": truncate_text(content), "ts": m.get("ts")})
            continue
        for block in m.get("blocks") or []:
            if block.get("type") != "tool_call":
                continue
            out.append({"role": "tool", "name": block.get("name", "?"), "status": block.get("status", "?"), "ts": m.get("ts")})
    return out
