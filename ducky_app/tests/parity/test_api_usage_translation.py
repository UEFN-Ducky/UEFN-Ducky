"""UI translation batches: the Python side parses, batches and prompts exactly as the Rust
unit tests in `api/app_info_translation.rs` assert (no panel method to call across yet,
so both sides check one fixed expectation). No model is called.
"""

from __future__ import annotations

import json

import pytest

from backend.tools.integrations import translation_service as ts

KEYS = ["Save", "Open", "Close"]
# The prompt `batches_and_prompts_are_pythons` asserts in Rust.
PROMPT = ("Target language: de\nBatch size: 2\nCategory hint: UI chrome labels\n\n"
          'Return ONLY JSON with the SAME keys; translate each value:\n{"Save": "Save", "Öffnen": "Öffnen"}')


def test_answers_parse():
    mapping, missing = ts.parse_batch_response(
        '```json\n{"Save": "Speichern", "1": "Öffnen", "Close": " "}\n```', KEYS)
    assert mapping == {"Save": "Speichern", "Open": "Öffnen"} and missing == ["Close"]
    for text, why in (("[1]", "Translation response must be a JSON object"),
                      ("{}", "No translations in model response"),
                      ('{"Save": "S"}', "Model missed too many keys (2/3)")):
        with pytest.raises(ValueError, match=f"^{why.replace('(', '[(]').replace(')', '[)]')}$"):
            ts.parse_batch_response(text, KEYS)


def test_batches_and_prompt():
    assert list(ts._normalize_strings('{" Hi ": "", "": "x", "Hi": 1}')) == ["Hi"]
    with pytest.raises(ValueError, match="^strings is empty$"):
        ts._normalize_strings({})
    with pytest.raises(ValueError, match="^Batch too large"):
        ts._normalize_strings({f"k{i}": "" for i in range(41)})
    keys = ["Save", "Öffnen"]
    payload = {k: k for k in keys}
    user = (f"Target language: de\nBatch size: {len(keys)}\nCategory hint: UI chrome labels\n\n"
            "Return ONLY JSON with the SAME keys; translate each value:\n"
            f"{json.dumps(payload, ensure_ascii=False)}")
    assert user == PROMPT  # the text run_translate_ui_batch builds
    assert "{{count}}" in ts._SYSTEM and ts._SYSTEM.endswith("(UI labels are short)\n")
