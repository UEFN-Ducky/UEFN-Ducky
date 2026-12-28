from __future__ import annotations

from backend.store.repos.chat_search_text import fts_query, preview


def test_a_query_is_quoted_and_two_words_also_match_joined() -> None:
    assert fts_query("  ") == ""
    assert fts_query('say "hi"') == '("say" """hi""") OR "say_""hi"""'
    assert fts_query("door") == '"door"'


def test_a_preview_shows_a_dozen_words_around_the_hit() -> None:
    text = " ".join(f"w{i}" for i in range(20)) + " door " + " ".join(f"v{i}" for i in range(20))
    assert preview(text, "door") == "…w15 w16 w17 w18 w19 door v0 v1 v2 v3 v4 v5…"
    assert preview("the door is open", "door") == "the door is open"
    assert preview("nothing here", "door") == "nothing here"
